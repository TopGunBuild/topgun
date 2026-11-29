//! Inbound op-rate budgets for the client data plane.
//!
//! The `tower_governor` rate limiter only guards the admin/login HTTP routes;
//! the data plane relies on aggregate load shedding (`MAX_IN_FLIGHT` +
//! worker-inbox `Overloaded`), which bounds total in-flight work but not a
//! single abusive caller. The budgets here cap each caller's op rate so one
//! flood is throttled (the client is told to back off with a 429) without
//! starving others and without tearing the connection down.
//!
//! A budget belongs to a caller, not to a socket (`TG-RATE-002`): every
//! connection of one principal (tenant, `sub`, kind), or of one client address
//! when no token was verified, draws from one [`TokenBucket`] in the node's
//! [`SubjectBudgets`] table, so opening more connections does not buy more
//! throughput. A guest is also charged to its tenant's budget for its address,
//! because an app backend can mint any number of guest `sub`s for one visitor.
//!
//! A connection resolves its [`BudgetHandle`] once and keeps it; a charge locks
//! only the buckets it holds, never a shard of the table, so callers of
//! different budgets never contend. Entries are removed on the lookup path by a
//! sweep that runs at most once per [`SWEEP_INTERVAL`] and takes only buckets
//! that are full and that no handle holds, so eviction changes no answer.

use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use dashmap::mapref::entry::Entry;
use dashmap::DashMap;
use http::HeaderMap;
use parking_lot::Mutex;
use tokio::time::Instant;
use topgun_core::types::{Principal, PrincipalKind};
use tracing::warn;

/// The least time between two sweeps of a [`SubjectBudgets`] table.
pub const SWEEP_INTERVAL: Duration = Duration::from_secs(10);

/// Gauge: the number of entries of the node's budget table (approximate
/// between updates; [`SubjectBudgets::len`] is exact).
pub const METRIC_OP_RATE_SUBJECTS: &str = "topgun_op_rate_subjects";

/// Counter: charges a budget refused, labelled by `transport` (`ws`, `http`).
pub const METRIC_OP_RATE_REFUSALS_TOTAL: &str = "topgun_op_rate_refusals_total";

/// A monotonic token bucket.
///
/// Tokens refill continuously at `refill_per_sec` up to `capacity` (the burst
/// ceiling). Each accepted op consumes tokens equal to its cost; when the
/// bucket cannot cover the cost the op is rejected (the caller backs the client
/// off) but the connection survives and recovers as tokens refill — "отбой, не
/// падение".
///
/// A `refill_per_sec` of 0 disables limiting entirely; [`SubjectBudgets`] then
/// hands out handles with no bucket, which allow every op.
#[derive(Debug)]
pub struct TokenBucket {
    capacity: f64,
    tokens: f64,
    refill_per_sec: f64,
    last_refill: Instant,
}

impl TokenBucket {
    /// Creates a full bucket as of `now`.
    ///
    /// `refill_per_sec` is the sustained ops/second; `burst` is the bucket
    /// capacity (the most ops that can be accepted instantaneously after an idle
    /// period). `burst` is floored to 1 when non-zero refill is configured so a
    /// misconfigured `burst = 0` cannot wedge the connection.
    #[must_use]
    pub fn new(refill_per_sec: u32, burst: u32, now: Instant) -> Self {
        let capacity = if refill_per_sec > 0 {
            f64::from(burst.max(1))
        } else {
            f64::from(burst)
        };
        Self {
            capacity,
            tokens: capacity,
            refill_per_sec: f64::from(refill_per_sec),
            last_refill: now,
        }
    }

    /// Whether limiting is disabled (refill rate 0).
    #[must_use]
    pub fn is_disabled(&self) -> bool {
        self.refill_per_sec <= 0.0
    }

    /// Adds the tokens earned since the last refill, as of `now`.
    ///
    /// `last_refill` never moves back: callers sharing a bucket can reach its
    /// lock with crossing instants, and moving it back to the older one would
    /// let the next refill pay for that interval a second time.
    pub fn refill_at(&mut self, now: Instant) {
        let elapsed = now
            .saturating_duration_since(self.last_refill)
            .as_secs_f64();
        self.last_refill = self.last_refill.max(now);
        self.tokens = (self.tokens + elapsed * self.refill_per_sec).min(self.capacity);
    }

    /// Whether the bucket holds the cost, clamped as [`consume`](Self::consume)
    /// takes it.
    #[must_use]
    pub fn covers(&self, cost: u32) -> bool {
        self.tokens >= self.clamped(cost)
    }

    /// Takes the cost, clamped to the capacity so a single legitimate op (or
    /// batch) larger than the burst ceiling is never permanently rejected — it
    /// drains a full bucket and the next ops wait for refill.
    pub fn consume(&mut self, cost: u32) {
        self.tokens -= self.clamped(cost);
    }

    /// Seconds until the bucket holds the clamped cost, at the refill rate.
    #[must_use]
    pub fn deficit_secs(&self, cost: u32) -> f64 {
        (self.clamped(cost) - self.tokens).max(0.0) / self.refill_per_sec
    }

    fn clamped(&self, cost: u32) -> f64 {
        f64::from(cost).min(self.capacity)
    }

    /// Whether the bucket would be full at `now`, so that a fresh bucket would
    /// give every answer it gives.
    fn would_be_full_at(&self, now: Instant) -> bool {
        let elapsed = now
            .saturating_duration_since(self.last_refill)
            .as_secs_f64();
        self.tokens + elapsed * self.refill_per_sec >= self.capacity
    }
}

/// The key a budget is kept under (`TG-RATE-002`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum BudgetKey {
    /// A verified token: the triple a refresh may not change (roles excluded).
    Principal {
        tenant: Option<String>,
        kind: KeyKind,
        id: String,
    },
    /// No verified token: the client address, or `None` when the server was
    /// served without peer addresses.
    Address(Option<AddressKey>),
    /// A guest's address within its tenant, a key space apart from `Address`.
    GuestAddress {
        tenant: Option<String>,
        addr: Option<AddressKey>,
    },
}

/// The kind of a principal, as a budget key holds it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum KeyKind {
    User,
    Guest,
}

impl KeyKind {
    // No wildcard arm: a new kind of principal must fail the build here rather
    // than be keyed as one of these.
    fn of(kind: PrincipalKind) -> Self {
        match kind {
            PrincipalKind::User => Self::User,
            PrincipalKind::Guest => Self::Guest,
        }
    }
}

/// A client address as a budget key holds it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum AddressKey {
    V4(std::net::Ipv4Addr),
    /// An IPv6 host is keyed by its /64, so rotating addresses within the
    /// prefix a host is given does not mint fresh budgets.
    V6Prefix64([u8; 8]),
}

impl AddressKey {
    fn of(ip: IpAddr) -> Self {
        match ip.to_canonical() {
            IpAddr::V4(v4) => Self::V4(v4),
            IpAddr::V6(v6) => {
                let mut prefix = [0u8; 8];
                prefix.copy_from_slice(&v6.octets()[..8]);
                Self::V6Prefix64(prefix)
            }
        }
    }
}

/// The budgets one caller is charged to.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CallerKeys {
    pub subject: BudgetKey,
    pub guest_address: Option<BudgetKey>,
}

impl CallerKeys {
    /// The keys of a caller with this principal (if any) from this address.
    ///
    /// Roles are not part of a key: a role change is the same caller, and
    /// keying by roles would let a client multiply its budget by holding tokens
    /// with different role sets.
    #[must_use]
    pub fn for_caller(principal: Option<&Principal>, addr: Option<IpAddr>) -> Self {
        let addr = addr.map(AddressKey::of);
        match principal {
            None => Self {
                subject: BudgetKey::Address(addr),
                guest_address: None,
            },
            Some(p) => {
                let kind = KeyKind::of(p.kind);
                let guest_address = (kind == KeyKind::Guest).then(|| BudgetKey::GuestAddress {
                    tenant: p.tenant.clone(),
                    addr,
                });
                Self {
                    subject: BudgetKey::Principal {
                        tenant: p.tenant.clone(),
                        kind,
                        id: p.id.clone(),
                    },
                    guest_address,
                }
            }
        }
    }
}

/// The client address of a request: the rightmost forwarded address when the
/// operator trusts a proxy in front (see [`trusted_forwarded_ip`]), else the
/// socket peer; `None` when neither is known.
#[must_use]
pub fn client_address(
    peer: Option<SocketAddr>,
    headers: &HeaderMap,
    trust_forwarded_for: bool,
) -> Option<IpAddr> {
    if trust_forwarded_for {
        if let Some(ip) = trusted_forwarded_ip(headers) {
            return Some(ip);
        }
    }
    peer.map(|p| p.ip())
}

/// Extracts the client IP a trusted proxy attributed to the request, reading
/// the **rightmost** `X-Forwarded-For` entry (then `X-Real-IP`).
///
/// This is the security-critical detail. A reverse proxy that appends to XFF
/// (nginx's `$proxy_add_x_forwarded_for`) produces
/// `<client-forgeable values…>, <real peer the proxy saw>`: the entry the
/// closest trusted proxy appended is the **last** one, and the client controls
/// only the entries to its left. Reading the rightmost entry therefore bounds an
/// attacker — they cannot move their own request into another IP's bucket or
/// spin up fresh buckets by rotating a forged value, because anything they put
/// in the header lands to the left of the proxy's appended IP and is ignored.
/// (`tower_governor`'s `SmartIpKeyExtractor` reads the *leftmost* entry, which is
/// exactly the forgeable position, so it is unsafe for rate-limit keying behind
/// an appending proxy — hence this bespoke extractor.)
///
/// Only the rightmost entry is read: when it does not parse (`unknown`, an
/// address with a port), the header counts as absent rather than walking left
/// into the entries the client wrote. Returns `None` when no forwarding header
/// carries a parseable IP this way, so the caller falls back to the socket peer
/// address.
pub(crate) fn trusted_forwarded_ip(headers: &HeaderMap) -> Option<IpAddr> {
    headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        // The rightmost entry, appended by the closest proxy, or nothing.
        .and_then(|s| s.rsplit(',').next())
        .and_then(|p| p.trim().parse().ok())
        .or_else(|| {
            // X-Real-IP is a single value the proxy overwrites, not a client-
            // appendable list, so it is safe to take as-is when present.
            headers
                .get("x-real-ip")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse().ok())
        })
}

/// The answer to a charge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Charge {
    Allowed,
    /// `retry_after` is a hint: another holder of the same budget may spend
    /// the tokens first.
    Refused {
        retry_after: Duration,
    },
}

type SharedBucket = Arc<Mutex<TokenBucket>>;

/// The node's op-rate budgets, one per key, shared by every holder of a handle
/// (`TG-RATE-002`).
#[derive(Debug)]
pub struct SubjectBudgets {
    buckets: DashMap<BudgetKey, SharedBucket>,
    refill_per_sec: u32,
    burst: u32,
    disabled: bool,
    created: Instant,
    /// Nanoseconds since `created` of the last sweep; never moves back.
    last_sweep_ns: AtomicU64,
    entries: AtomicUsize,
    unknown_address_warned: AtomicBool,
}

impl SubjectBudgets {
    /// An empty table whose budgets refill at `refill_per_sec` up to `burst`;
    /// a refill of 0 disables limiting. Registers the table's metrics at zero,
    /// so a scrape before the first caller reads an explicit zero.
    #[must_use]
    pub fn new(refill_per_sec: u32, burst: u32) -> Self {
        let created = Instant::now();
        metrics::gauge!(METRIC_OP_RATE_SUBJECTS).set(0.0);
        for transport in ["ws", "http"] {
            metrics::counter!(METRIC_OP_RATE_REFUSALS_TOTAL, "transport" => transport).increment(0);
        }
        Self {
            buckets: DashMap::new(),
            refill_per_sec,
            burst,
            disabled: TokenBucket::new(refill_per_sec, burst, created).is_disabled(),
            created,
            last_sweep_ns: AtomicU64::new(0),
            entries: AtomicUsize::new(0),
            unknown_address_warned: AtomicBool::new(false),
        }
    }

    /// The caller's handle on its budgets as of `now`, creating a full bucket
    /// for each key the table does not hold.
    #[must_use]
    pub fn handle_at(&self, keys: &CallerKeys, now: Instant) -> BudgetHandle {
        if self.disabled {
            return BudgetHandle {
                subject: None,
                guest_address: None,
            };
        }
        // Before any lookup, so the sweep never runs while this caller holds a
        // shard guard.
        self.maybe_sweep(now);
        // Each lookup releases its shard guard before the next one takes one:
        // holding one key's guard while taking the other's could deadlock two
        // guests whose keys hash to crossed shards.
        let subject = self.bucket_for(&keys.subject, now);
        let guest_address = keys
            .guest_address
            .as_ref()
            .map(|key| self.bucket_for(key, now));
        BudgetHandle {
            subject: Some(subject),
            guest_address,
        }
    }

    /// [`handle_at`](Self::handle_at) as of the current instant.
    #[must_use]
    pub fn handle(&self, keys: &CallerKeys) -> BudgetHandle {
        self.handle_at(keys, Instant::now())
    }

    /// The number of entries the table holds.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.load(Ordering::Acquire)
    }

    /// Whether the table holds no entry.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn bucket_for(&self, key: &BudgetKey, now: Instant) -> SharedBucket {
        if let Some(bucket) = self.buckets.get(key) {
            return Arc::clone(bucket.value());
        }
        let (bucket, created) = match self.buckets.entry(key.clone()) {
            Entry::Occupied(entry) => (Arc::clone(entry.get()), false),
            Entry::Vacant(entry) => {
                let bucket = Arc::new(Mutex::new(TokenBucket::new(
                    self.refill_per_sec,
                    self.burst,
                    now,
                )));
                entry.insert(Arc::clone(&bucket));
                (bucket, true)
            }
        };
        if created {
            let entries = self.entries.fetch_add(1, Ordering::AcqRel) + 1;
            set_subjects_gauge(entries);
            let unknown = matches!(
                key,
                BudgetKey::Address(None) | BudgetKey::GuestAddress { addr: None, .. }
            );
            if unknown && !self.unknown_address_warned.swap(true, Ordering::AcqRel) {
                warn!(
                    "op budget: no client address is known; every anonymous caller (and every \
                     guest of a tenant) shares one budget — serve the router with connect info"
                );
            }
        }
        bucket
    }

    /// Sweeps when `now` is at least [`SWEEP_INTERVAL`] after the last sweep;
    /// of concurrent callers only the one whose exchange succeeds sweeps.
    fn maybe_sweep(&self, now: Instant) {
        let now_ns = u64::try_from(now.saturating_duration_since(self.created).as_nanos())
            .unwrap_or(u64::MAX);
        let last = self.last_sweep_ns.load(Ordering::Acquire);
        let interval_ns = u64::try_from(SWEEP_INTERVAL.as_nanos()).unwrap_or(u64::MAX);
        if now_ns < last.saturating_add(interval_ns) {
            return;
        }
        if self
            .last_sweep_ns
            .compare_exchange(last, now_ns, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            self.sweep(now);
        }
    }

    /// Removes every entry no handle holds whose bucket would be full at `now`.
    ///
    /// An entry with a live holder is never removed: a connection holding an
    /// evicted bucket and a new one holding a fresh bucket would be two budgets
    /// for one caller. No holder can appear meanwhile, because cloning the
    /// entry's `Arc` needs the shard lock `retain` holds. A full unheld bucket
    /// is indistinguishable from a new one, so the removal changes no answer.
    fn sweep(&self, now: Instant) {
        self.buckets.retain(|_, bucket| {
            if Arc::strong_count(bucket) > 1 || !bucket.lock().would_be_full_at(now) {
                return true;
            }
            self.entries.fetch_sub(1, Ordering::AcqRel);
            false
        });
        set_subjects_gauge(self.len());
    }
}

#[allow(clippy::cast_precision_loss)]
fn set_subjects_gauge(entries: usize) {
    metrics::gauge!(METRIC_OP_RATE_SUBJECTS).set(entries as f64);
}

/// One caller's hold on its budgets: its subject's bucket and, for a guest, its
/// tenant's address bucket. Holding it keeps both entries in the table.
#[derive(Debug)]
pub struct BudgetHandle {
    subject: Option<SharedBucket>,
    guest_address: Option<SharedBucket>,
}

impl BudgetHandle {
    /// Charges `cost` as of `now` to every budget the handle holds, all or
    /// nothing. A handle with no bucket (a disabled table) allows every charge.
    #[must_use]
    pub fn charge_at(&self, cost: u32, now: Instant) -> Charge {
        let Some(subject) = &self.subject else {
            return Charge::Allowed;
        };
        // One fixed order — the subject's bucket, then the guest address's —
        // and no handle holds two buckets of one kind, so no lock cycle.
        let mut subject = subject.lock();
        subject.refill_at(now);
        match &self.guest_address {
            None => {
                if subject.covers(cost) {
                    subject.consume(cost);
                    Charge::Allowed
                } else {
                    Charge::Refused {
                        retry_after: retry_after(subject.deficit_secs(cost)),
                    }
                }
            }
            Some(guest_address) => {
                let mut guest_address = guest_address.lock();
                guest_address.refill_at(now);
                if subject.covers(cost) && guest_address.covers(cost) {
                    subject.consume(cost);
                    guest_address.consume(cost);
                    Charge::Allowed
                } else {
                    Charge::Refused {
                        retry_after: retry_after(
                            subject
                                .deficit_secs(cost)
                                .max(guest_address.deficit_secs(cost)),
                        ),
                    }
                }
            }
        }
    }

    /// [`charge_at`](Self::charge_at) as of the current instant.
    #[must_use]
    pub fn charge(&self, cost: u32) -> Charge {
        self.charge_at(cost, Instant::now())
    }
}

/// A deficit in seconds as a retry hint: rounded up to whole seconds, at
/// least one.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn retry_after(deficit_secs: f64) -> Duration {
    Duration::from_secs((deficit_secs.ceil() as u64).max(1))
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use metrics_exporter_prometheus::PrometheusBuilder;

    use super::*;

    /// One charge on a bucket the test owns: the steps a handle runs.
    fn take(b: &mut TokenBucket, cost: u32, now: Instant) -> bool {
        b.refill_at(now);
        if b.covers(cost) {
            b.consume(cost);
            true
        } else {
            false
        }
    }

    fn principal(tenant: Option<&str>, kind: PrincipalKind, id: &str, roles: &[&str]) -> Principal {
        Principal {
            id: id.to_string(),
            roles: roles.iter().map(ToString::to_string).collect(),
            tenant: tenant.map(ToString::to_string),
            kind,
        }
    }

    fn user(id: &str) -> CallerKeys {
        CallerKeys::for_caller(Some(&principal(None, PrincipalKind::User, id, &[])), None)
    }

    fn guest(tenant: &str, id: &str, ip: IpAddr) -> CallerKeys {
        CallerKeys::for_caller(
            Some(&principal(Some(tenant), PrincipalKind::Guest, id, &[])),
            Some(ip),
        )
    }

    const LOCAL: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

    // ---- TokenBucket ----

    #[test]
    fn allows_up_to_burst_then_throttles() {
        // Flood within a single instant: burst 10 allows 10 single-op consumes,
        // the 11th is throttled (rejected, not a panic) — отбой, не падение.
        let t0 = Instant::now();
        let mut b = TokenBucket::new(100, 10, t0);
        for i in 0..10 {
            assert!(take(&mut b, 1, t0), "op {i} within burst must pass");
        }
        assert!(
            !take(&mut b, 1, t0),
            "op past burst must be throttled, not crash"
        );
    }

    #[test]
    fn refills_over_time_and_recovers() {
        // After exhausting the burst, the bucket recovers as time passes — the
        // peer is slowed, never permanently shut out.
        let t0 = Instant::now();
        let mut b = TokenBucket::new(100, 10, t0); // 100 ops/sec
        for _ in 0..10 {
            assert!(take(&mut b, 1, t0));
        }
        assert!(!take(&mut b, 1, t0));

        // 100ms later → 10 tokens refilled (100/sec * 0.1s).
        let t1 = t0 + Duration::from_millis(100);
        for _ in 0..10 {
            assert!(take(&mut b, 1, t1), "bucket must recover after refill");
        }
        assert!(!take(&mut b, 1, t1));
    }

    #[test]
    fn batch_cost_drains_proportionally() {
        let t0 = Instant::now();
        let mut b = TokenBucket::new(1_000, 100, t0);
        // One 60-op batch then a 40-op batch exactly drains the burst of 100.
        assert!(take(&mut b, 60, t0));
        assert!(take(&mut b, 40, t0));
        // Bucket empty: a further op is throttled.
        assert!(!take(&mut b, 1, t0));
    }

    #[test]
    fn oversized_op_clamped_not_permanently_rejected() {
        // A single op whose cost exceeds the burst ceiling still passes against a
        // full bucket (cost clamped to capacity) instead of wedging forever.
        let t0 = Instant::now();
        let mut b = TokenBucket::new(1_000, 100, t0);
        assert!(
            take(&mut b, 10_000, t0),
            "oversized op must pass against a full bucket"
        );
        // It drained the bucket, so the next op waits for refill.
        assert!(!take(&mut b, 1, t0));
    }

    #[test]
    fn zero_burst_with_refill_is_floored_to_one() {
        let t0 = Instant::now();
        let mut b = TokenBucket::new(100, 0, t0);
        // Floored to capacity 1 so a misconfig cannot wedge the connection.
        assert!(take(&mut b, 1, t0));
        assert!(!take(&mut b, 1, t0));
    }

    #[test]
    fn crossing_instants_never_refill_twice() {
        let t0 = Instant::now();
        let mut b = TokenBucket::new(1, 100, t0);
        assert!(take(&mut b, 100, t0), "drain");
        let t1 = t0 + Duration::from_secs(5);
        let t2 = t0 + Duration::from_secs(10);
        let t3 = t0 + Duration::from_secs(20);
        b.refill_at(t2);
        // A caller that read its clock earlier reaches the lock later.
        b.refill_at(t1);
        b.refill_at(t3);
        // A single refill from the drain to t3 earns 20 tokens at 1/s.
        assert!(b.covers(20));
        assert!(!b.covers(21), "the interval t1..t2 was refilled twice");
    }

    // ---- keys ----

    #[test]
    fn a_principal_key_ignores_roles() {
        let a = principal(Some("t"), PrincipalKind::User, "u", &["admin"]);
        let b = principal(Some("t"), PrincipalKind::User, "u", &["reader", "writer"]);
        assert_eq!(
            CallerKeys::for_caller(Some(&a), Some(LOCAL)),
            CallerKeys::for_caller(Some(&b), Some(LOCAL)),
        );
    }

    #[test]
    fn tenant_kind_and_id_each_split_the_key() {
        let key = |tenant, kind, id| {
            CallerKeys::for_caller(Some(&principal(tenant, kind, id, &[])), Some(LOCAL)).subject
        };
        let base = key(None, PrincipalKind::User, "u");
        assert_ne!(base, key(Some("a"), PrincipalKind::User, "u"), "tenant");
        assert_ne!(base, key(None, PrincipalKind::Guest, "u"), "kind");
        assert_ne!(base, key(None, PrincipalKind::User, "v"), "sub");
        assert_eq!(base, key(None, PrincipalKind::User, "u"));
    }

    #[test]
    fn a_guest_has_a_guest_address_key_and_a_user_none() {
        let g = guest("a", "g", LOCAL);
        assert_eq!(
            g.guest_address,
            Some(BudgetKey::GuestAddress {
                tenant: Some("a".to_string()),
                addr: Some(AddressKey::V4(Ipv4Addr::LOCALHOST)),
            })
        );
        let u = CallerKeys::for_caller(
            Some(&principal(Some("a"), PrincipalKind::User, "g", &[])),
            Some(LOCAL),
        );
        assert_eq!(u.guest_address, None);
        assert_eq!(
            CallerKeys::for_caller(None, Some(LOCAL)).guest_address,
            None
        );
    }

    #[test]
    fn a_guest_address_is_not_the_anonymous_address() {
        let anonymous = CallerKeys::for_caller(None, Some(LOCAL)).subject;
        let guest_address = guest("a", "g", LOCAL).guest_address.expect("a guest key");
        assert_ne!(anonymous, guest_address);
        assert_ne!(
            guest_address,
            guest("b", "g", LOCAL).guest_address.expect("a guest key"),
            "two tenants, two keys"
        );
    }

    #[test]
    fn an_ipv6_host_is_keyed_by_its_64_prefix() {
        let a: IpAddr = "2001:db8:1:2:aaaa::1".parse().expect("ipv6");
        let b: IpAddr = "2001:db8:1:2:bbbb::9".parse().expect("ipv6");
        let other: IpAddr = "2001:db8:1:3::1".parse().expect("ipv6");
        let key = |ip| CallerKeys::for_caller(None, Some(ip)).subject;
        assert_eq!(key(a), key(b));
        assert_ne!(key(a), key(other));
    }

    #[test]
    fn a_mapped_ipv4_is_the_ipv4_key() {
        let mapped = IpAddr::V6(Ipv4Addr::new(10, 1, 2, 3).to_ipv6_mapped());
        let v4 = IpAddr::V4(Ipv4Addr::new(10, 1, 2, 3));
        assert_eq!(
            CallerKeys::for_caller(None, Some(mapped)).subject,
            BudgetKey::Address(Some(AddressKey::V4(Ipv4Addr::new(10, 1, 2, 3)))),
        );
        assert_eq!(
            CallerKeys::for_caller(None, Some(mapped)),
            CallerKeys::for_caller(None, Some(v4)),
        );
    }

    #[test]
    fn forwarded_headers_count_only_when_trusted() {
        let peer: SocketAddr = "192.0.2.1:4000".parse().expect("addr");
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-forwarded-for",
            "203.0.113.9, 198.51.100.7".parse().expect("header"),
        );
        assert_eq!(
            client_address(Some(peer), &headers, false),
            Some(peer.ip()),
            "an untrusted header is ignored"
        );
        assert_eq!(
            client_address(Some(peer), &headers, true),
            Some("198.51.100.7".parse().expect("ip")),
            "the rightmost forwarded entry"
        );
        let mut real_ip = HeaderMap::new();
        real_ip.insert("x-real-ip", "198.51.100.8".parse().expect("header"));
        assert_eq!(
            client_address(Some(peer), &real_ip, true),
            Some("198.51.100.8".parse().expect("ip"))
        );
        assert_eq!(
            client_address(Some(peer), &HeaderMap::new(), true),
            Some(peer.ip()),
            "trusted, but no header: the peer"
        );
    }

    #[test]
    fn an_unparsable_rightmost_entry_is_no_forwarded_address() {
        let peer: SocketAddr = "192.0.2.1:4000".parse().expect("addr");
        for value in ["1.2.3.4, unknown", "1.2.3.4, 5.6.7.8:443"] {
            let mut headers = HeaderMap::new();
            headers.insert("x-forwarded-for", value.parse().expect("header"));
            assert_eq!(
                client_address(Some(peer), &headers, true),
                Some(peer.ip()),
                "{value}: the client-written entry to the left is never read"
            );
            // The header then counts as absent, so X-Real-IP is read as it is
            // without one: taken when it parses, else the peer.
            headers.insert("x-real-ip", "198.51.100.8".parse().expect("header"));
            assert_eq!(
                client_address(Some(peer), &headers, true),
                Some("198.51.100.8".parse().expect("ip")),
                "{value}: X-Real-IP is the fallback"
            );
            headers.insert("x-real-ip", "unknown".parse().expect("header"));
            assert_eq!(
                client_address(Some(peer), &headers, true),
                Some(peer.ip()),
                "{value}: an X-Real-IP that does not parse leaves the peer"
            );
        }
    }

    #[test]
    fn no_peer_is_the_unknown_address() {
        assert_eq!(client_address(None, &HeaderMap::new(), false), None);
        assert_eq!(client_address(None, &HeaderMap::new(), true), None);
        assert_eq!(
            CallerKeys::for_caller(None, None),
            CallerKeys {
                subject: BudgetKey::Address(None),
                guest_address: None,
            }
        );
    }

    // ---- the shared table ----

    #[test]
    fn two_handles_of_one_key_share_one_bucket() {
        let table = SubjectBudgets::new(1, 10);
        let t0 = Instant::now();
        let first = table.handle_at(&user("u"), t0);
        let second = table.handle_at(&user("u"), t0);
        assert_eq!(first.charge_at(6, t0), Charge::Allowed);
        assert!(matches!(second.charge_at(6, t0), Charge::Refused { .. }));
        assert_eq!(table.len(), 1);
    }

    #[test]
    fn distinct_keys_are_independent() {
        let table = SubjectBudgets::new(1, 10);
        let t0 = Instant::now();
        let a = table.handle_at(&user("a"), t0);
        let b = table.handle_at(&user("b"), t0);
        assert_eq!(a.charge_at(10, t0), Charge::Allowed);
        assert_eq!(b.charge_at(10, t0), Charge::Allowed);
        assert!(matches!(a.charge_at(1, t0), Charge::Refused { .. }));
        assert_eq!(table.len(), 2);
    }

    #[test]
    fn a_disabled_table_allows_and_holds_nothing() {
        let table = SubjectBudgets::new(0, 0);
        let t0 = Instant::now();
        let handle = table.handle_at(&user("u"), t0);
        for _ in 0..10_000 {
            assert_eq!(handle.charge_at(1_000, t0), Charge::Allowed);
        }
        let _guest = table.handle_at(&guest("a", "g", LOCAL), t0);
        assert_eq!(table.len(), 0);
        assert!(table.buckets.is_empty());
    }

    #[test]
    fn concurrent_charges_never_overspend() {
        let table = SubjectBudgets::new(1, 1_000);
        let t0 = Instant::now();
        let start = std::sync::Barrier::new(8);
        let allowed = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    let handle = table.handle_at(&user("u"), t0);
                    start.wait();
                    for _ in 0..1_000 {
                        if handle.charge_at(1, t0) == Charge::Allowed {
                            allowed.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                });
            }
        });
        assert_eq!(allowed.load(Ordering::Relaxed), 1_000);
    }

    #[test]
    fn a_guest_charge_is_all_or_nothing() {
        let table = SubjectBudgets::new(1, 10);
        let t0 = Instant::now();
        // Another guest of the tenant at the address drains the address budget.
        let other = table.handle_at(&guest("a", "other", LOCAL), t0);
        assert_eq!(other.charge_at(10, t0), Charge::Allowed);

        let keys = guest("a", "g", LOCAL);
        let handle = table.handle_at(&keys, t0);
        assert!(matches!(handle.charge_at(1, t0), Charge::Refused { .. }));
        // The refused charge took nothing from the guest's own subject budget.
        let subject_only = table.handle_at(
            &CallerKeys {
                subject: keys.subject.clone(),
                guest_address: None,
            },
            t0,
        );
        assert_eq!(subject_only.charge_at(10, t0), Charge::Allowed);
    }

    #[test]
    fn guests_of_one_tenant_and_address_share_the_guest_budget() {
        let table = SubjectBudgets::new(1, 10);
        let t0 = Instant::now();
        let first = table.handle_at(&guest("a", "g1", LOCAL), t0);
        assert_eq!(first.charge_at(10, t0), Charge::Allowed);
        let second = table.handle_at(&guest("a", "g2", LOCAL), t0);
        assert!(matches!(second.charge_at(1, t0), Charge::Refused { .. }));
        // Another tenant's guest, a user and an anonymous caller at the address
        // do not draw on it.
        let other_tenant = table.handle_at(&guest("b", "g3", LOCAL), t0);
        assert_eq!(other_tenant.charge_at(10, t0), Charge::Allowed);
        let user_there = table.handle_at(
            &CallerKeys::for_caller(
                Some(&principal(Some("a"), PrincipalKind::User, "u", &[])),
                Some(LOCAL),
            ),
            t0,
        );
        assert_eq!(user_there.charge_at(10, t0), Charge::Allowed);
        let anonymous = table.handle_at(&CallerKeys::for_caller(None, Some(LOCAL)), t0);
        assert_eq!(anonymous.charge_at(10, t0), Charge::Allowed);
    }

    #[test]
    fn the_unknown_address_warns_once() {
        let table = SubjectBudgets::new(1, 10);
        let t0 = Instant::now();
        let _known = table.handle_at(&CallerKeys::for_caller(None, Some(LOCAL)), t0);
        assert!(!table.unknown_address_warned.load(Ordering::Acquire));
        let first = table.handle_at(&CallerKeys::for_caller(None, None), t0);
        assert!(table.unknown_address_warned.load(Ordering::Acquire));
        let second = table.handle_at(&CallerKeys::for_caller(None, None), t0);
        let _guest = table.handle_at(&guest_without_address(), t0);
        assert!(table.unknown_address_warned.load(Ordering::Acquire));
        drop((first, second));
    }

    fn guest_without_address() -> CallerKeys {
        CallerKeys::for_caller(
            Some(&principal(Some("a"), PrincipalKind::Guest, "g", &[])),
            None,
        )
    }

    // ---- Retry-After ----

    fn refusal(rate: u32, burst: u32, cost: u32) -> Duration {
        let table = SubjectBudgets::new(rate, burst);
        let t0 = Instant::now();
        let handle = table.handle_at(&user("u"), t0);
        assert_eq!(handle.charge_at(burst, t0), Charge::Allowed, "drain");
        match handle.charge_at(cost, t0) {
            Charge::Refused { retry_after } => retry_after,
            Charge::Allowed => panic!("a drained bucket must refuse"),
        }
    }

    #[test]
    fn retry_after_is_the_deficit_over_the_rate_rounded_up() {
        // Cost 25 is clamped to the capacity of 10: 10 tokens at 10/s.
        assert_eq!(refusal(10, 10, 25), Duration::from_secs(1));
        assert_eq!(refusal(1, 50, 7), Duration::from_secs(7));
        // 3 tokens at 2/s is 1.5 s, rounded up.
        assert_eq!(refusal(2, 10, 3), Duration::from_secs(2));
    }

    #[test]
    fn retry_after_is_never_zero() {
        // A deficit of 1 ms, and of 1.5 s: the hint never comes before the
        // tokens do, and is never zero.
        assert_eq!(refusal(1_000, 10, 1), Duration::from_secs(1));
        assert!(refusal(2, 10, 3) >= Duration::from_millis(1_500));
    }

    // ---- eviction ----

    fn holds(table: &SubjectBudgets, keys: &CallerKeys) -> bool {
        table.buckets.contains_key(&keys.subject)
    }

    #[test]
    fn a_sweep_removes_full_unheld_buckets_only() {
        // Rate 10, burst 100: a drained bucket is full again after 10 s.
        let table = SubjectBudgets::new(10, 100);
        let t0 = Instant::now();
        let sweep_at = t0 + SWEEP_INTERVAL;
        let charge = |keys: &CallerKeys, cost, at| {
            assert_eq!(
                table.handle_at(keys, at).charge_at(cost, at),
                Charge::Allowed
            );
        };
        let (drained, idle, half, held) =
            (user("drained"), user("idle"), user("half"), user("held"));
        charge(&idle, 10, t0);
        let _held = table.handle_at(&held, t0);
        charge(&half, 100, t0 + Duration::from_secs(5));
        charge(&drained, 100, sweep_at - Duration::from_millis(1));
        assert_eq!(table.len(), 4);

        let _trigger = table.handle_at(&user("trigger"), sweep_at);
        assert!(holds(&table, &drained));
        assert!(holds(&table, &half));
        assert!(holds(&table, &held));
        assert!(!holds(&table, &idle), "a full unheld bucket is removed");
        assert_eq!(table.len(), 4, "drained, half, held and the trigger");
    }

    #[test]
    fn a_held_entry_is_never_evicted() {
        let table = SubjectBudgets::new(10, 100);
        let t0 = Instant::now();
        let keys = user("u");
        let handle = table.handle_at(&keys, t0);
        let sweep_at = t0 + SWEEP_INTERVAL;
        drop(table.handle_at(&user("trigger"), sweep_at));
        assert!(holds(&table, &keys), "a held full entry survives the sweep");

        let later = table.handle_at(&keys, sweep_at);
        assert_eq!(handle.charge_at(100, sweep_at), Charge::Allowed);
        assert!(
            matches!(later.charge_at(1, sweep_at), Charge::Refused { .. }),
            "a new handle shares the held bucket"
        );
        drop(handle);
        drop(later);
        drop(table.handle_at(&user("trigger"), sweep_at + SWEEP_INTERVAL));
        assert!(!holds(&table, &keys), "once unheld and full it is removed");
    }

    #[test]
    fn eviction_is_unobservable() {
        let kept = SubjectBudgets::new(5, 20);
        let swept = SubjectBudgets::new(5, 20);
        let t0 = Instant::now();
        let keys = [
            user("a"),
            user("b"),
            guest("t", "g", LOCAL),
            guest("t", "h", LOCAL),
        ];
        let mut answers = (Vec::new(), Vec::new());
        for step in 0u32..400 {
            let at = t0 + Duration::from_millis(u64::from(step) * 137);
            let k = &keys[(step as usize * 7) % keys.len()];
            let cost = 1 + (step * 13) % 9;
            answers.0.push(kept.handle_at(k, at).charge_at(cost, at));
            answers.1.push(swept.handle_at(k, at).charge_at(cost, at));
            swept.sweep(at);
        }
        assert!(answers
            .0
            .iter()
            .any(|c| matches!(c, Charge::Refused { .. })));
        assert_eq!(answers.0, answers.1);
    }

    #[test]
    fn a_sweep_runs_at_most_once_per_interval() {
        let table = SubjectBudgets::new(10, 100);
        let t0 = Instant::now();
        drop(table.handle_at(&user("a"), t0));
        drop(table.handle_at(&user("b"), t0 + SWEEP_INTERVAL));
        assert!(
            !holds(&table, &user("a")),
            "the first sweep, at one interval"
        );

        drop(table.handle_at(&user("a"), t0 + SWEEP_INTERVAL));
        drop(table.handle_at(&user("c"), t0 + SWEEP_INTERVAL + Duration::from_secs(9)));
        assert!(
            holds(&table, &user("a")),
            "no second sweep within the interval"
        );
        // A caller whose clock reads behind the last sweep never sweeps.
        drop(table.handle_at(&user("d"), t0 + Duration::from_secs(1)));
        assert!(holds(&table, &user("a")));

        drop(table.handle_at(&user("e"), t0 + SWEEP_INTERVAL * 2));
        assert!(
            !holds(&table, &user("a")),
            "the next sweep, one interval later"
        );
        assert_eq!(table.len(), 1, "only the caller's own fresh entry");
    }

    #[test]
    fn the_subjects_gauge_follows_the_table() {
        let recorder = PrometheusBuilder::new().build_recorder();
        let render = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            let table = SubjectBudgets::new(10, 100);
            let t0 = Instant::now();
            let rendered = render.render();
            assert!(rendered.contains("topgun_op_rate_subjects 0"), "{rendered}");
            assert!(
                rendered.contains("topgun_op_rate_refusals_total{transport=\"ws\"} 0"),
                "{rendered}"
            );
            assert!(
                rendered.contains("topgun_op_rate_refusals_total{transport=\"http\"} 0"),
                "{rendered}"
            );

            let a = table.handle_at(&user("a"), t0);
            let g = table.handle_at(&guest("t", "g", LOCAL), t0);
            assert_eq!(table.len(), 3);
            assert!(render.render().contains("topgun_op_rate_subjects 3"));

            drop((a, g));
            drop(table.handle_at(&user("b"), t0 + SWEEP_INTERVAL));
            assert_eq!(table.len(), 1);
            assert!(render.render().contains("topgun_op_rate_subjects 1"));
        });
    }
}
