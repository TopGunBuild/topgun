//! Memory, eviction cost and check allocations of the applied-op replay index.
//!
//! * `replay_index_memory_at_caps` — the live bytes the index holds with its
//!   marks at the node cap (2^20: every partition's reserve, then the pool) and
//!   its floors filled with 2^17 scope-and-origin pairs (2048 scopes × 64
//!   origins), and per entry. Reported, not gated.
//! * `mark_eviction_cost` — with every reserve and the pool full of marks no
//!   one touches again, the time of 10^5 mark inserts of fresh scopes and
//!   origins, each of which evicts: once all in one partition, once spread over
//!   every partition. Gated: the median must stay at or below 2 µs and the p99
//!   at or below 20 µs.
//! * `known_scope_check_allocates_nothing` — 10^4 checks of known scopes and
//!   origins, replays and not, each relinking a node that is not at the LRU
//!   head, and the first of them freeing a node its floor emptied, allocate 0
//!   bytes.
//!
//! Only the public API is used. A local measurement, not a CI guard: CI never
//! enables `count-alloc`, and the counters are process-global, so it is
//! meaningful only single-threaded:
//! `cargo test --release -p topgun-server --features count-alloc --test replay_index_memory -- --ignored --test-threads=1 --nocapture`

#![cfg(feature = "count-alloc")]
// Counters and gauges render integer counts, exact in an f64, so comparing
// them with `==` is exact.
#![allow(
    clippy::float_cmp,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]

use std::alloc::System;
use std::hint::black_box;
use std::time::Instant;

use metrics_exporter_prometheus::{PrometheusBuilder, PrometheusRecorder};
use stats_alloc::{Stats, StatsAlloc, INSTRUMENTED_SYSTEM};

use topgun_core::hash_to_partition;
use topgun_core::messages::base::{OpOrigin, OpOriginFloors};
use topgun_core::messages::ClientOp;
use topgun_core::types::PrincipalKind;
use topgun_core::PARTITION_COUNT;
use topgun_server::service::domain::crdt::applied_ops::{
    AppliedOps, ReplayCheck, ReplayEvidence, ReplayKey, ReplayScope, DEFAULT_MARK_CAP,
    DEFAULT_PARTITION_RESERVE, FLOOR_STRIPES,
};

#[global_allocator]
static ALLOC: &StatsAlloc<System> = &INSTRUMENTED_SYSTEM;

const PARTITIONS: usize = PARTITION_COUNT as usize;

/// Marks per scope and origin when filling: one engine's run of ids.
const IDS_PER_ORIGIN: usize = 64;

fn origin(tag: u64, n: u64) -> OpOrigin {
    OpOrigin::from_hex(&format!("{tag:016x}{n:016x}")).expect("32 hex digits")
}

fn scope(principal_id: &str) -> ReplayScope<'_> {
    ReplayScope {
        tenant: Some("tenant"),
        principal_id,
        kind: PrincipalKind::User,
    }
}

/// One op key per partition, so a test can aim a mark at a partition.
fn partition_keys() -> Vec<String> {
    let mut keys: Vec<Option<String>> = vec![None; PARTITIONS];
    let mut missing = PARTITIONS;
    for n in 0u64.. {
        let key = format!("key-{n}");
        let slot = &mut keys[hash_to_partition(&key) as usize];
        if slot.is_none() {
            *slot = Some(key);
            missing -= 1;
            if missing == 0 {
                break;
            }
        }
    }
    keys.into_iter().map(Option::unwrap).collect()
}

fn op(key: &str, map_name: &str, origin: OpOrigin, id: u64) -> ClientOp {
    ClientOp {
        id: Some(id.to_string()),
        map_name: map_name.to_owned(),
        key: key.to_owned(),
        op_origin: Some(origin),
        ..ClientOp::default()
    }
}

/// Bytes allocated and not freed between two readings.
fn live_bytes(before: &Stats, after: &Stats) -> i64 {
    (after.bytes_allocated as i64 - before.bytes_allocated as i64)
        - (after.bytes_deallocated as i64 - before.bytes_deallocated as i64)
        + (after.bytes_reallocated as i64 - before.bytes_reallocated as i64)
}

fn series(rendered: &str, series: &str) -> f64 {
    rendered
        .lines()
        .find_map(|line| {
            line.strip_prefix(series)?
                .strip_prefix(' ')?
                .trim()
                .parse()
                .ok()
        })
        .unwrap_or_else(|| panic!("{series} not rendered:\n{rendered}"))
}

fn evictions(recorder: &PrometheusRecorder) -> f64 {
    let rendered = recorder.handle().render();
    series(
        &rendered,
        r#"topgun_op_replay_evictions_total{evidence="mark"}"#,
    ) + series(
        &rendered,
        r#"topgun_op_replay_evictions_total{evidence="mark_superseded"}"#,
    )
}

fn recorded() -> (PrometheusRecorder, AppliedOps) {
    let recorder = PrometheusBuilder::new().build_recorder();
    let ops = metrics::with_local_recorder(&recorder, AppliedOps::new);
    (recorder, ops)
}

/// Fills the marks to the node cap: mark `m` goes to partition `m % 271`, so
/// every partition takes its reserve and then its share of the pool, in runs
/// of [`IDS_PER_ORIGIN`] ids per origin. No mark is touched again afterwards.
fn fill_marks(ops: &AppliedOps, principal_id: &str, keys: &[String]) {
    let filler = scope(principal_id);
    let mut ops_of: Vec<ClientOp> = keys
        .iter()
        .map(|key| op(key, "map", origin(0, 0), 0))
        .collect();
    for m in 0..DEFAULT_MARK_CAP {
        let partition = m % PARTITIONS;
        let nth = m / PARTITIONS;
        let client_op = &mut ops_of[partition];
        client_op.op_origin = Some(origin(partition as u64 + 1, (nth / IDS_PER_ORIGIN) as u64));
        client_op.id = Some(nth.to_string());
        let k = ops.replay_key(filler, client_op).expect("identity");
        ops.mark(&k);
    }
}

#[test]
#[ignore = "local measurement under the counting allocator"]
fn replay_index_memory_at_caps() {
    let keys = partition_keys();
    let (recorder, ops) = recorded();

    let before = INSTRUMENTED_SYSTEM.stats();
    fill_marks(&ops, "filler", &keys);
    let after_marks = INSTRUMENTED_SYSTEM.stats();
    let rendered = recorder.handle().render();
    let marks = series(&rendered, "topgun_op_replay_marks");
    assert_eq!(marks, DEFAULT_MARK_CAP as f64);
    assert_eq!(evictions(&recorder), 0.0);
    let marks_bytes = live_bytes(&before, &after_marks);

    let principals: Vec<String> = (0..2048).map(|n| format!("principal-{n}")).collect();
    let floors = OpOriginFloors::from_pairs((0..64).map(|n| (origin(9, n), 1_000)));
    let before_floors = INSTRUMENTED_SYSTEM.stats();
    for principal in &principals {
        ops.raise_floors(scope(principal), &floors);
    }
    let after_floors = INSTRUMENTED_SYSTEM.stats();
    let rendered = recorder.handle().render();
    let floors_held = series(&rendered, "topgun_op_replay_floors");
    let floors_evicted = series(
        &rendered,
        r#"topgun_op_replay_evictions_total{evidence="floor"}"#,
    );
    let floors_bytes = live_bytes(&before_floors, &after_floors);
    assert_eq!(floors_held + floors_evicted, 2048.0 * 64.0);

    println!("R14 replay index memory at caps (release, default caps)");
    println!(
        "  marks: {marks} held ({} per partition reserve, {} scope-and-origin runs of {IDS_PER_ORIGIN} ids), live bytes {marks_bytes}, per mark {:.1}",
        DEFAULT_PARTITION_RESERVE,
        DEFAULT_MARK_CAP / IDS_PER_ORIGIN,
        marks_bytes as f64 / marks
    );
    println!(
        "  floors: {floors_held} held of {} reported over {FLOOR_STRIPES} stripes ({floors_evicted} evicted by stripe skew), live bytes {floors_bytes}, per floor {:.1}",
        2048 * 64,
        floors_bytes as f64 / floors_held
    );
    println!(
        "  total live bytes {} ({:.1} MiB)",
        marks_bytes + floors_bytes,
        (marks_bytes + floors_bytes) as f64 / f64::from(1 << 20)
    );
}

fn percentile(sorted: &[u64], pct: usize) -> u64 {
    sorted[(sorted.len() * pct / 100).min(sorted.len() - 1)]
}

/// Times `inserts` fresh marks into a full index and returns the sorted
/// nanoseconds per insert and the evictions they made.
fn eviction_arm(keys: &[String], partition_of: impl Fn(usize) -> usize) -> (Vec<u64>, f64) {
    const INSERTS: usize = 100_000;
    let (recorder, ops) = recorded();
    fill_marks(&ops, "filler", keys);
    assert_eq!(evictions(&recorder), 0.0);
    let s = scope("fresh");
    let mut ops_of: Vec<ClientOp> = keys
        .iter()
        .map(|key| op(key, "map", origin(0, 0), 1))
        .collect();
    let fresh: Vec<ReplayKey<'_>> = (0..INSERTS)
        .map(|n| {
            let o = &mut ops_of[partition_of(n)];
            o.op_origin = Some(origin(u64::MAX, n as u64));
            ops.replay_key(s, o).expect("identity")
        })
        .collect();
    let mut nanos = Vec::with_capacity(INSERTS);
    for k in &fresh {
        let start = Instant::now();
        ops.mark(black_box(k));
        nanos.push(start.elapsed().as_nanos() as u64);
    }
    let evicted = evictions(&recorder);
    nanos.sort_unstable();
    (nanos, evicted)
}

#[test]
#[ignore = "local measurement under the counting allocator"]
fn mark_eviction_cost() {
    let keys = partition_keys();
    println!("R9b mark eviction cost (release, default caps, 2^20 dead marks, 10^5 inserts)");
    let mut breach = Vec::new();
    for (arm, spread) in [("one partition", false), ("every partition", true)] {
        let (nanos, evicted) = eviction_arm(&keys, |n| if spread { n % PARTITIONS } else { 0 });
        let (median, p99, max) = (
            percentile(&nanos, 50),
            percentile(&nanos, 99),
            *nanos.last().unwrap(),
        );
        println!("  {arm}: median {median} ns, p99 {p99} ns, max {max} ns, evictions {evicted}");
        assert_eq!(
            evicted,
            nanos.len() as f64,
            "{arm}: every insert must evict"
        );
        if median > 2_000 || p99 > 20_000 {
            breach.push(format!("{arm}: median {median} ns, p99 {p99} ns"));
        }
    }
    assert!(
        breach.is_empty(),
        "STOP: eviction cost above the ceiling (median 2 µs, p99 20 µs): {breach:?}"
    );
}

#[test]
#[ignore = "local measurement under the counting allocator"]
fn known_scope_check_allocates_nothing() {
    const CHECKS: usize = 10_000;
    let keys = partition_keys();
    let key = keys[0].as_str();
    let (_recorder, ops) = recorded();
    let s = scope("checker");
    // Four scopes and origins in one partition; the fourth's floor is raised
    // above every mark it holds, so its first check frees its node.
    let origins: Vec<OpOrigin> = (0..4).map(|n| origin(7, n)).collect();
    for o in &origins {
        for id in 0..10 {
            ops.mark(&ops.replay_key(s, &op(key, "map", *o, id)).unwrap());
        }
    }
    ops.raise_floors(s, &OpOriginFloors::from_pairs([(origins[3], 100)]));

    // Built outside the region: the freed scope first, then the three others
    // in turn, so every check relinks a node that is not at the head; replays
    // by mark, ids never marked, and another map's fingerprint.
    let mut probes: Vec<ClientOp> = Vec::new();
    probes.push(op(key, "map", origins[3], 5));
    for n in 1..CHECKS {
        let o = origins[n % 3];
        probes.push(match n % 4 {
            0 | 1 => op(key, "map", o, (n % 10) as u64),
            2 => op(key, "map", o, 50 + (n % 10) as u64),
            _ => op(key, "other-map", o, (n % 10) as u64),
        });
    }
    let checks: Vec<ReplayKey<'_>> = probes
        .iter()
        .map(|p| ops.replay_key(s, p).unwrap())
        .collect();
    assert!(checks
        .iter()
        .all(|k| k.partition() == checks[0].partition()));
    let mut answers = [0usize; 3];

    let before = INSTRUMENTED_SYSTEM.stats();
    for k in &checks {
        let slot = match ops.check(black_box(k)) {
            ReplayCheck::Apply => 0,
            ReplayCheck::Replay(ReplayEvidence::Mark) => 1,
            ReplayCheck::Replay(ReplayEvidence::Floor) => 2,
        };
        answers[slot] += 1;
    }
    let after = INSTRUMENTED_SYSTEM.stats();

    let allocated = after.bytes_allocated - before.bytes_allocated;
    let allocations = after.allocations - before.allocations;
    let reallocations = after.reallocations - before.reallocations;
    let freed = after.bytes_deallocated - before.bytes_deallocated;
    println!(
        "R9c {CHECKS} known-scope checks: {allocated} bytes allocated, {allocations} allocations, {reallocations} reallocations, {freed} bytes freed; answers apply/mark/floor = {answers:?}"
    );
    assert_eq!(answers[2], 1, "the freed scope's check is a floor replay");
    assert!(answers[1] > 0 && answers[0] > 0);
    assert!(freed > 0, "the first check must free the floored node");
    assert_eq!(allocated, 0);
    assert_eq!(allocations, 0);
    assert_eq!(reallocations, 0);
}
