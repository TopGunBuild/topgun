# Mutant evidence: live snapshot watermark and own stamps (TG-LIVE-008 clause (b))

Each named mutant was applied as an uncommitted diff to the branch, built, run against the tests
below, shown red, and reverted; the tree was confirmed green after each. Compiler warnings are
trimmed from the outputs; diffs and failing lines are verbatim. Line numbers in a diff are those
of the commit it was applied to.

| Mutant | What it breaks | AC | Caught by | Section |
|---|---|---|---|---|
| M5a | watermark minted after the fence (subscribe site) | AC5a | tg_live_008_a_subscribe_watermark_is_minted_before_its_fence | `G2-M5a` |
| M5a (re-snapshot site) | watermark minted after the re-snapshot fence | AC6b | tg_live_008_a_resnapshot_watermark_is_minted_before_its_fence only (the AC6b marked-stream tests stay green: see the note) | `G3-M5a-resnapshot` |
| M5b | watermark from the wall clock | AC5a | tg_live_008_a_subscribe_watermark_is_minted_before_its_fence, tg_live_008_a_resnapshot_watermark_is_minted_before_its_fence, tg_live_008_an_empty_live_snapshot_carries_a_watermark | `G2-M5b` |
| M5c | watermark on the coded overflow answer | AC5b | tg_live_008_every_non_success_live_answer_sets_code_and_no_watermark, tg_live_008_a_subscribe_overflow_pair_leads_without_a_watermark | `G2-M5c` |
| M5d | QueryService given the OperationService clock | AC5b | tg_live_008_query_service_mints_from_the_write_admission_clock | `G2-M5d` |
| M5e | watermark only when results is non-empty | AC5b | tg_live_008_an_empty_live_snapshot_carries_a_watermark | `G2-M5e` |
| M5f | query_sub_failed_frame carries a watermark | AC5c | tg_live_008_every_non_success_live_answer_sets_code_and_no_watermark | `G2-M5f` |
| M5g | the subscribe overflow pair leading frame keeps the watermark | AC5c | tg_live_008_a_subscribe_overflow_pair_leads_without_a_watermark | `G2-M5g` |
| M5h | QueryRespPayload::default() gives a zero-stamp watermark | AC5c | query_resp_payload_default_has_no_watermark_and_no_own_stamps | `G2-M5h` |
| M5i | watermark omitted when the query has a cursor | AC5b | tg_live_008_a_cursored_live_snapshot_carries_a_watermark | `G2-M5i` |
| M6a | own stamps not recorded at route | AC6 | tg_live_008_an_own_write_captured_above_the_watermark_is_in_own_stamps | `G3-M6a` |
| M6b | a later arrival of the key replaces the own stamp | AC6 | a_key_keeps_the_highest_own_stamp_routed_while_active, tg_live_008_an_own_write_captured_above_the_watermark_is_in_own_stamps | `G3-M6b` |
| M6c | no watermark on the re-snapshot | AC6b | both marked-stream tests, tg_live_008_a_resnapshot_watermark_is_minted_before_its_fence | `G3-M6c` |
| M6d | re-snapshot watermark minted before its activate | AC6b | both marked-stream tests, tg_live_008_a_resnapshot_watermark_is_minted_before_its_fence | `G3-M6d` |
| M10b | watermark serialized as nil when absent | AC10 | query_resp_without_the_new_fields_is_byte_identical_to_the_older_encoding | `G4-M10b` |
| R10(e) strict | QueryRespPayloadSchema made strict | AC10 | QueryManager.confirmCompat (e) | `G4-R10e-strict` |
| R10(c) own rows | client drops the rows ownStamps names | AC10 | QueryManager.confirmCompat (c) | `G4-R10c-ownrows` |
| base binary | server built from 708af449, before the watermark | AC11 | own-write-confirm: empty-snapshot arm and race arm | `G4-AC11-base` |
| M5a (binary) | M5a built into the release binary | AC11 | own-write-confirm race arm, red at run 4 of 5 (probabilistic) | `G4-AC11-M5a` |
| M6a (binary) | M6a built into the release binary | AC11 | NOT caught on the wire: green in 5 of 5 runs (see the note) | `G4-AC11-M6a` |
| M6a (sim) | M6a, simulation | AC12 | sim_a_writer_subscribing_during_its_own_writes_ends_each_by_a_frame_or_its_snapshot | `G4-AC12-M6a` |
| M5a (sim) | M5a, simulation | AC12 | sim_a_writer_subscribing_during_its_own_writes_ends_each_by_a_frame_or_its_snapshot (a flicker: ends on an older row) | `G4-AC12-M5a` |
| M6c (sim) | M6c, simulation | AC12 | sim_a_marked_writer_stream_ends_each_own_op_by_a_frame_or_its_resnapshot | `G4-AC12-M6c` |

## Notes

- **M5a at the re-snapshot site (AC6b).** The three marked-stream tests stay green on it: in each
  of them the own write is delivered before the re-snapshot activates its buffer, so its stamp is
  below a watermark minted after the fence as well. The re-snapshot mint-before-fence property is
  enforced by `tg_live_008_a_resnapshot_watermark_is_minted_before_its_fence` alone.
- **M6a on the wire (AC11).** In every run measured no snapshot of the race arm captured an own
  write above its watermark (the window between the mint and the close is the lane fence, a few
  microseconds on an idle node), so the wire arm cannot see a missing `ownStamps`. M6a is caught
  deterministically by `tg_live_008_an_own_write_captured_above_the_watermark_is_in_own_stamps`
  and by the simulation arm, whose parked lanes hold the fence open.
- **M5a on the wire (AC11)** is caught by the race arm only when a racing write lands between the
  fence and the mutant mint and is delivered after the close: red at run 4 of 5.

## `G2-M5a`

```
### Mutant M5a (SPEC-452c2 G2), base commit 288ca659
## Diff
diff --git a/packages/server-rust/src/service/domain/query.rs b/packages/server-rust/src/service/domain/query.rs
index d5b528eb..2bc45e5a 100644
--- a/packages/server-rust/src/service/domain/query.rs
+++ b/packages/server-rust/src/service/domain/query.rs
@@ -2519,8 +2519,6 @@ impl QueryService {
             ))));
         };
 
-        let mut snapshot = snapshot;
-        snapshot.watermark = self.mint_watermark();
         // Every write the scan read took its lane ticket before its apply: once
         // the fence passes, each is delivered, and captured if its delivery ran
         // while the buffer was open, so no queued older value of a key can be
@@ -2529,6 +2527,8 @@ impl QueryService {
         #[cfg(test)]
         self.query_registry
             .probe(&map_name, Step::Fenced, &query_id);
+        let mut snapshot = snapshot;
+        snapshot.watermark = self.mint_watermark();
 
         let closed = self.deliver_live_snapshot(
             snapshot,

## Command
cargo test --release -p topgun-server --lib tg_live_008

## Output
test service::domain::query::tests::tg_live_008_a_one_shot_answer_carries_no_watermark ... ok
test bootstrap::tests::tg_live_008_query_service_mints_from_the_write_admission_clock ... ok
test service::domain::query::tests::tg_live_008_a_cursored_live_snapshot_carries_a_watermark ... ok
test service::domain::query::tests::tg_live_008_an_empty_live_snapshot_carries_a_watermark ... ok
test service::domain::query::tests::tg_live_008_a_subscribe_watermark_is_minted_before_its_fence ... FAILED
test service::domain::query::tests::tg_live_008_a_resnapshot_watermark_is_minted_before_its_fence ... ok
test service::domain::query::tests::tg_live_008_a_subscribe_overflow_pair_leads_without_a_watermark ... ok
test service::domain::query::tests::tg_live_008_every_non_success_live_answer_sets_code_and_no_watermark ... ok
thread 'service::domain::query::tests::tg_live_008_a_subscribe_watermark_is_minted_before_its_fence' (46545257) panicked at packages/server-rust/src/service/domain/query.rs:10857:13:
late, admitted after the fence began, stamped 4000000000000:5:test-node, is above the watermark 4000000000000:6:test-node
test result: FAILED. 7 passed; 1 failed; 0 ignored; 0 measured; 3438 filtered out; finished in 0.14s
```

## `G3-M5a-resnapshot`

```
### Mutant M5a-resnapshot (SPEC-452c2 G3), base commit 3eba5434
## Diff
diff --git a/packages/server-rust/src/service/domain/query.rs b/packages/server-rust/src/service/domain/query.rs
index e0364e28..96f3f32d 100644
--- a/packages/server-rust/src/service/domain/query.rs
+++ b/packages/server-rust/src/service/domain/query.rs
@@ -2855,10 +2855,10 @@ impl QueryService {
             Some(&sub.live_window),
         );
         drop(scan_permit);
-        let mut snapshot = snapshot;
-        snapshot.watermark = self.mint_watermark();
         // 7. Every write the scan read is delivered, or captured.
         self.query_registry.fence_lanes().await;
+        let mut snapshot = snapshot;
+        snapshot.watermark = self.mint_watermark();
         // 8. The close.
         let closed = self.deliver_live_snapshot(
             snapshot,

## Command
cargo test --release -p topgun-server --lib -- tg_live_008 delta_buffer

## Result (exit 101)
test query::delta_buffer::tests::the_bound_counts_distinct_keys_of_any_event_kind ... ok
test query::delta_buffer::tests::a_sealed_buffer_owns_every_write_and_records_none ... ok
test query::delta_buffer::tests::a_none_event_is_recorded_and_replaces_an_earlier_value ... ok
test query::delta_buffer::tests::the_last_arrival_of_a_key_wins_whatever_its_stamp ... ok
test query::delta_buffer::tests::a_key_keeps_the_highest_own_stamp_routed_while_active ... ok
test query::delta_buffer::tests::close_with_live_reopens_the_live_path ... ok
test bootstrap::tests::tg_live_008_query_service_mints_from_the_write_admission_clock ... ok
test service::domain::query::tests::tg_live_008_a_one_shot_answer_carries_no_watermark ... ok
test service::domain::query::tests::tg_live_008_a_subscribe_watermark_is_minted_before_its_fence ... ok
test service::domain::query::tests::tg_live_008_a_cursored_live_snapshot_carries_a_watermark ... ok
test service::domain::query::tests::tg_live_008_an_empty_live_snapshot_carries_a_watermark ... ok
test service::domain::query::tests::tg_live_008_an_own_write_captured_above_the_watermark_is_in_own_stamps ... ok
test service::domain::query::tests::tg_live_008_a_resnapshot_watermark_is_minted_before_its_fence ... FAILED
test service::domain::query::tests::tg_live_008_a_writer_stream_marked_by_a_failed_encode_is_covered_by_its_resnapshot ... ok
test service::domain::query::tests::tg_live_008_a_writer_stream_marked_by_a_stage_overflow_is_covered_by_its_resnapshot ... ok
test service::domain::query::tests::tg_live_008_a_subscribe_overflow_pair_leads_without_a_watermark ... ok
test service::domain::query::tests::tg_live_008_a_marked_writer_stream_whose_resnapshot_overflows_is_covered_by_the_resubscribe ... ok
test service::domain::query::tests::tg_live_008_every_non_success_live_answer_sets_code_and_no_watermark ... ok
thread 'service::domain::query::tests::tg_live_008_a_resnapshot_watermark_is_minted_before_its_fence' (48892518) panicked at packages/server-rust/src/service/domain/query.rs:10873:13:
failures:
test result: FAILED. 17 passed; 1 failed; 0 ignored; 0 measured; 3433 filtered out; finished in 0.19s
```

## `G2-M5b`

```
### Mutant M5b (SPEC-452c2 G2), base commit 288ca659
## Diff
diff --git a/packages/server-rust/src/service/domain/query.rs b/packages/server-rust/src/service/domain/query.rs
index d5b528eb..9d392c25 100644
--- a/packages/server-rust/src/service/domain/query.rs
+++ b/packages/server-rust/src/service/domain/query.rs
@@ -2549,7 +2549,11 @@ impl QueryService {
     /// delivers it before the close; no write ever gets this stamp itself.
     /// `None` without the node clock (tests).
     fn mint_watermark(&self) -> Option<Timestamp> {
-        self.node_hlc.as_ref().map(|hlc| hlc.lock().now())
+        self.node_hlc.as_ref().map(|hlc| Timestamp {
+            millis: topgun_core::ClockSource::now(&topgun_core::SystemClock),
+            counter: 0,
+            node_id: hlc.lock().node_id().to_string(),
+        })
     }
 
     /// The node clock the service mints watermarks with, for the wiring test.

## Command
cargo test --release -p topgun-server --lib tg_live_008

## Output
test bootstrap::tests::tg_live_008_query_service_mints_from_the_write_admission_clock ... ok
test service::domain::query::tests::tg_live_008_a_one_shot_answer_carries_no_watermark ... ok
test service::domain::query::tests::tg_live_008_a_cursored_live_snapshot_carries_a_watermark ... ok
test service::domain::query::tests::tg_live_008_a_subscribe_watermark_is_minted_before_its_fence ... FAILED
test service::domain::query::tests::tg_live_008_an_empty_live_snapshot_carries_a_watermark ... FAILED
test service::domain::query::tests::tg_live_008_a_resnapshot_watermark_is_minted_before_its_fence ... FAILED
test service::domain::query::tests::tg_live_008_a_subscribe_overflow_pair_leads_without_a_watermark ... ok
test service::domain::query::tests::tg_live_008_every_non_success_live_answer_sets_code_and_no_watermark ... ok
thread 'service::domain::query::tests::tg_live_008_a_subscribe_watermark_is_minted_before_its_fence' (46712865) panicked at packages/server-rust/src/service/domain/query.rs:10855:13:
k1 stamped 4000000000000:0:test-node is below the watermark 1797751064053:0:test-node
thread 'service::domain::query::tests::tg_live_008_an_empty_live_snapshot_carries_a_watermark' (46712866) panicked at packages/server-rust/src/service/domain/query.rs:10981:9:
it covers the write it leaves out
thread 'service::domain::query::tests::tg_live_008_a_resnapshot_watermark_is_minted_before_its_fence' (46712863) panicked at packages/server-rust/src/service/domain/query.rs:10855:13:
k1 stamped 4000000000000:0:test-node is below the watermark 1797751064055:0:test-node
test result: FAILED. 5 passed; 3 failed; 0 ignored; 0 measured; 3438 filtered out; finished in 0.14s
```

## `G2-M5c`

```
### Mutant M5c (SPEC-452c2 G2), base commit 288ca659
## Diff
diff --git a/packages/server-rust/src/service/domain/query.rs b/packages/server-rust/src/service/domain/query.rs
index d5b528eb..ec2bcf21 100644
--- a/packages/server-rust/src/service/domain/query.rs
+++ b/packages/server-rust/src/service/domain/query.rs
@@ -2625,6 +2625,7 @@ impl QueryService {
                     query_id: query_id.to_string(),
                     error: Some(reason.error().to_string()),
                     code: Some(QUERY_SNAPSHOT_OVERFLOW.to_string()),
+                    watermark: self.mint_watermark(),
                     ..Default::default()
                 },
             })

## Command
cargo test --release -p topgun-server --lib tg_live_008

## Output
test bootstrap::tests::tg_live_008_query_service_mints_from_the_write_admission_clock ... ok
test service::domain::query::tests::tg_live_008_a_one_shot_answer_carries_no_watermark ... ok
test service::domain::query::tests::tg_live_008_a_cursored_live_snapshot_carries_a_watermark ... ok
test service::domain::query::tests::tg_live_008_a_subscribe_watermark_is_minted_before_its_fence ... ok
test service::domain::query::tests::tg_live_008_an_empty_live_snapshot_carries_a_watermark ... ok
test service::domain::query::tests::tg_live_008_a_resnapshot_watermark_is_minted_before_its_fence ... ok
test service::domain::query::tests::tg_live_008_a_subscribe_overflow_pair_leads_without_a_watermark ... FAILED
test service::domain::query::tests::tg_live_008_every_non_success_live_answer_sets_code_and_no_watermark ... FAILED
thread 'service::domain::query::tests::tg_live_008_a_subscribe_overflow_pair_leads_without_a_watermark' (46967292) panicked at packages/server-rust/src/service/domain/query.rs:11124:9:
assertion `left == right` failed
  left: Some(Timestamp { millis: 4000000000000, counter: 4100, node_id: "test-node" })
 right: None
thread 'service::domain::query::tests::tg_live_008_every_non_success_live_answer_sets_code_and_no_watermark' (46967295) panicked at packages/server-rust/src/service/domain/query.rs:11105:13:
assertion `left == right` failed: subscribe overflow carries no watermark
  left: Some(Timestamp { millis: 4000000000000, counter: 4100, node_id: "test-node" })
 right: None
test result: FAILED. 6 passed; 2 failed; 0 ignored; 0 measured; 3438 filtered out; finished in 0.16s
```

## `G2-M5d`

```
### Mutant M5d (SPEC-452c2 G2), base commit 288ca659
## Diff
diff --git a/packages/server-rust/src/bootstrap.rs b/packages/server-rust/src/bootstrap.rs
index 2f59095c..b6633564 100644
--- a/packages/server-rust/src/bootstrap.rs
+++ b/packages/server-rust/src/bootstrap.rs
@@ -940,7 +940,7 @@ pub fn build_services(
     )
     // A live snapshot's watermark orders against op stamps only when minted
     // from the clock that mints them (TG-LIVE-008).
-    .with_node_hlc(Arc::clone(&wv_hlc));
+    .with_node_hlc(Arc::clone(&hlc));
     // In cluster mode, construct a ClusterQueryCoordinator using the real
     // connection_registry and record_store_factory available here, and wire it
     // into QueryService.  Single-node startup passes None and leaves query_svc

## Command
cargo test --release -p topgun-server --lib tg_live_008

## Output
test service::domain::query::tests::tg_live_008_a_one_shot_answer_carries_no_watermark ... ok
test service::domain::query::tests::tg_live_008_a_cursored_live_snapshot_carries_a_watermark ... ok
test service::domain::query::tests::tg_live_008_a_subscribe_watermark_is_minted_before_its_fence ... ok
test bootstrap::tests::tg_live_008_query_service_mints_from_the_write_admission_clock ... FAILED
test service::domain::query::tests::tg_live_008_an_empty_live_snapshot_carries_a_watermark ... ok
test service::domain::query::tests::tg_live_008_a_resnapshot_watermark_is_minted_before_its_fence ... ok
test service::domain::query::tests::tg_live_008_a_subscribe_overflow_pair_leads_without_a_watermark ... ok
test service::domain::query::tests::tg_live_008_every_non_success_live_answer_sets_code_and_no_watermark ... ok
thread 'bootstrap::tests::tg_live_008_query_service_mints_from_the_write_admission_clock' (47032233) panicked at packages/server-rust/src/bootstrap.rs:1365:9:
QueryService mints from the WriteAdmission clock
test result: FAILED. 7 passed; 1 failed; 0 ignored; 0 measured; 3438 filtered out; finished in 0.14s
```

## `G2-M5e`

```
### Mutant M5e (SPEC-452c2 G2), base commit 288ca659
## Diff
diff --git a/packages/server-rust/src/service/domain/query.rs b/packages/server-rust/src/service/domain/query.rs
index d5b528eb..86d65fd9 100644
--- a/packages/server-rust/src/service/domain/query.rs
+++ b/packages/server-rust/src/service/domain/query.rs
@@ -2520,7 +2520,9 @@ impl QueryService {
         };
 
         let mut snapshot = snapshot;
-        snapshot.watermark = self.mint_watermark();
+        if !snapshot.results.is_empty() {
+            snapshot.watermark = self.mint_watermark();
+        }
         // Every write the scan read took its lane ticket before its apply: once
         // the fence passes, each is delivered, and captured if its delivery ran
         // while the buffer was open, so no queued older value of a key can be
@@ -2840,7 +2842,9 @@ impl QueryService {
         );
         drop(scan_permit);
         let mut snapshot = snapshot;
-        snapshot.watermark = self.mint_watermark();
+        if !snapshot.results.is_empty() {
+            snapshot.watermark = self.mint_watermark();
+        }
         // 7. Every write the scan read is delivered, or captured.
         self.query_registry.fence_lanes().await;
         // 8. The close.

## Command
cargo test --release -p topgun-server --lib tg_live_008

## Output
test bootstrap::tests::tg_live_008_query_service_mints_from_the_write_admission_clock ... ok
test service::domain::query::tests::tg_live_008_a_one_shot_answer_carries_no_watermark ... ok
test service::domain::query::tests::tg_live_008_a_subscribe_watermark_is_minted_before_its_fence ... ok
test service::domain::query::tests::tg_live_008_a_cursored_live_snapshot_carries_a_watermark ... ok
test service::domain::query::tests::tg_live_008_an_empty_live_snapshot_carries_a_watermark ... FAILED
test service::domain::query::tests::tg_live_008_a_resnapshot_watermark_is_minted_before_its_fence ... ok
test service::domain::query::tests::tg_live_008_a_subscribe_overflow_pair_leads_without_a_watermark ... ok
test service::domain::query::tests::tg_live_008_every_non_success_live_answer_sets_code_and_no_watermark ... ok
thread 'service::domain::query::tests::tg_live_008_an_empty_live_snapshot_carries_a_watermark' (47144862) panicked at packages/server-rust/src/service/domain/query.rs:10973:9:
an empty map: QueryRespPayload { query_id: "q-live", results: [], next_cursor: None, has_more: None, cursor_status: Some(None), merkle_root_hash: None, error: None, code: None, watermark: None, own_stamps: None }
test result: FAILED. 7 passed; 1 failed; 0 ignored; 0 measured; 3438 filtered out; finished in 0.17s
```

## `G2-M5f`

```
### Mutant M5f (SPEC-452c2 G2), base commit 288ca659
## Diff
diff --git a/packages/server-rust/src/service/domain/query.rs b/packages/server-rust/src/service/domain/query.rs
index d5b528eb..7e1f6a59 100644
--- a/packages/server-rust/src/service/domain/query.rs
+++ b/packages/server-rust/src/service/domain/query.rs
@@ -186,6 +186,11 @@ pub(crate) fn query_sub_failed_frame(query_id: &str, error: &OperationError) ->
                 error.error_kind()
             )),
             code: Some(QUERY_FAILED.to_string()),
+            watermark: Some(Timestamp {
+                millis: 1,
+                counter: 0,
+                node_id: String::new(),
+            }),
             ..Default::default()
         },
     })

## Command
cargo test --release -p topgun-server --lib tg_live_008

## Output
test service::domain::query::tests::tg_live_008_a_one_shot_answer_carries_no_watermark ... ok
test bootstrap::tests::tg_live_008_query_service_mints_from_the_write_admission_clock ... ok
test service::domain::query::tests::tg_live_008_a_subscribe_watermark_is_minted_before_its_fence ... ok
test service::domain::query::tests::tg_live_008_a_cursored_live_snapshot_carries_a_watermark ... ok
test service::domain::query::tests::tg_live_008_an_empty_live_snapshot_carries_a_watermark ... ok
test service::domain::query::tests::tg_live_008_a_resnapshot_watermark_is_minted_before_its_fence ... ok
test service::domain::query::tests::tg_live_008_a_subscribe_overflow_pair_leads_without_a_watermark ... ok
test service::domain::query::tests::tg_live_008_every_non_success_live_answer_sets_code_and_no_watermark ... FAILED
thread 'service::domain::query::tests::tg_live_008_every_non_success_live_answer_sets_code_and_no_watermark' (47344545) panicked at packages/server-rust/src/service/domain/query.rs:11109:13:
assertion `left == right` failed: QUERY_FAILED (internal) carries no watermark
  left: Some(Timestamp { millis: 1, counter: 0, node_id: "" })
 right: None
test result: FAILED. 7 passed; 1 failed; 0 ignored; 0 measured; 3438 filtered out; finished in 0.15s
```

## `G2-M5g`

```
### Mutant M5g (SPEC-452c2 G2), base commit 288ca659
## Diff
diff --git a/packages/server-rust/src/service/domain/query.rs b/packages/server-rust/src/service/domain/query.rs
index d5b528eb..3023e88e 100644
--- a/packages/server-rust/src/service/domain/query.rs
+++ b/packages/server-rust/src/service/domain/query.rs
@@ -2661,7 +2661,6 @@ impl QueryService {
                         // cover no write by the watermark: the leading frame
                         // goes without it (TG-LIVE-008).
                         let snapshot = QueryRespPayload {
-                            watermark: None,
                             own_stamps: None,
                             ..snapshot
                         };

## Command
cargo test --release -p topgun-server --lib tg_live_008

## Output
test bootstrap::tests::tg_live_008_query_service_mints_from_the_write_admission_clock ... ok
test service::domain::query::tests::tg_live_008_a_one_shot_answer_carries_no_watermark ... ok
test service::domain::query::tests::tg_live_008_a_subscribe_watermark_is_minted_before_its_fence ... ok
test service::domain::query::tests::tg_live_008_a_cursored_live_snapshot_carries_a_watermark ... ok
test service::domain::query::tests::tg_live_008_an_empty_live_snapshot_carries_a_watermark ... ok
test service::domain::query::tests::tg_live_008_a_resnapshot_watermark_is_minted_before_its_fence ... ok
test service::domain::query::tests::tg_live_008_a_subscribe_overflow_pair_leads_without_a_watermark ... FAILED
test service::domain::query::tests::tg_live_008_every_non_success_live_answer_sets_code_and_no_watermark ... ok
thread 'service::domain::query::tests::tg_live_008_a_subscribe_overflow_pair_leads_without_a_watermark' (47445467) panicked at packages/server-rust/src/service/domain/query.rs:11119:9:
assertion `left == right` failed: the leading frame has no watermark
  left: Some(Timestamp { millis: 4000000000000, counter: 4099, node_id: "test-node" })
 right: None
test result: FAILED. 7 passed; 1 failed; 0 ignored; 0 measured; 3438 filtered out; finished in 0.15s
```

## `G2-M5h`

```
### Mutant M5h (SPEC-452c2 G2), base commit 288ca659
## Diff
diff --git a/packages/core-rust/src/messages/query.rs b/packages/core-rust/src/messages/query.rs
index c70cefda..3be75152 100644
--- a/packages/core-rust/src/messages/query.rs
+++ b/packages/core-rust/src/messages/query.rs
@@ -108,7 +108,7 @@ pub struct QueryResultEntry {
 /// Payload for a query response message.
 ///
 /// Maps to `QueryRespPayloadSchema` in `query-schemas.ts`.
-#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
+#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
 #[serde(rename_all = "camelCase")]
 pub struct QueryRespPayload {
     /// Identifier of the subscription this response is for.
@@ -153,6 +153,27 @@ pub struct QueryRespPayload {
     pub own_stamps: Option<Vec<KeyStamp>>,
 }
 
+impl Default for QueryRespPayload {
+    fn default() -> Self {
+        Self {
+            query_id: String::new(),
+            results: Vec::new(),
+            next_cursor: None,
+            has_more: None,
+            cursor_status: None,
+            merkle_root_hash: None,
+            error: None,
+            code: None,
+            watermark: Some(Timestamp {
+                millis: 0,
+                counter: 0,
+                node_id: String::new(),
+            }),
+            own_stamps: None,
+        }
+    }
+}
+
 /// The highest own write stamp a live snapshot captured for one key.
 ///
 /// Flat like `OpStamp`, keyed by the record key instead of the op id.

## Command
cargo test --release -p topgun-core --lib query_resp_payload_default

## Output
test messages::query::tests::query_resp_payload_default_constructs ... ok
test messages::query::tests::query_resp_payload_default_has_no_watermark_and_no_own_stamps ... FAILED
thread 'messages::query::tests::query_resp_payload_default_has_no_watermark_and_no_own_stamps' (47508981) panicked at packages/core-rust/src/messages/query.rs:569:9:
assertion `left == right` failed
  left: Some(Timestamp { millis: 0, counter: 0, node_id: "" })
 right: None
test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 571 filtered out; finished in 0.00s
```

## `G2-M5i`

```
### Mutant M5i (SPEC-452c2 G2), base commit 288ca659
## Diff
diff --git a/packages/server-rust/src/service/domain/query.rs b/packages/server-rust/src/service/domain/query.rs
index d5b528eb..b2a7001f 100644
--- a/packages/server-rust/src/service/domain/query.rs
+++ b/packages/server-rust/src/service/domain/query.rs
@@ -2520,7 +2520,9 @@ impl QueryService {
         };
 
         let mut snapshot = snapshot;
-        snapshot.watermark = self.mint_watermark();
+        if query.cursor.is_none() {
+            snapshot.watermark = self.mint_watermark();
+        }
         // Every write the scan read took its lane ticket before its apply: once
         // the fence passes, each is delivered, and captured if its delivery ran
         // while the buffer was open, so no queued older value of a key can be
@@ -2840,7 +2842,9 @@ impl QueryService {
         );
         drop(scan_permit);
         let mut snapshot = snapshot;
-        snapshot.watermark = self.mint_watermark();
+        if sub.query.cursor.is_none() {
+            snapshot.watermark = self.mint_watermark();
+        }
         // 7. Every write the scan read is delivered, or captured.
         self.query_registry.fence_lanes().await;
         // 8. The close.

## Command
cargo test --release -p topgun-server --lib tg_live_008

## Output
test bootstrap::tests::tg_live_008_query_service_mints_from_the_write_admission_clock ... ok
test service::domain::query::tests::tg_live_008_a_one_shot_answer_carries_no_watermark ... ok
test service::domain::query::tests::tg_live_008_a_subscribe_watermark_is_minted_before_its_fence ... ok
test service::domain::query::tests::tg_live_008_an_empty_live_snapshot_carries_a_watermark ... ok
test service::domain::query::tests::tg_live_008_a_cursored_live_snapshot_carries_a_watermark ... FAILED
test service::domain::query::tests::tg_live_008_a_resnapshot_watermark_is_minted_before_its_fence ... ok
test service::domain::query::tests::tg_live_008_a_subscribe_overflow_pair_leads_without_a_watermark ... ok
test service::domain::query::tests::tg_live_008_every_non_success_live_answer_sets_code_and_no_watermark ... ok
thread 'service::domain::query::tests::tg_live_008_a_cursored_live_snapshot_carries_a_watermark' (47244254) panicked at packages/server-rust/src/service/domain/query.rs:10992:9:
QueryRespPayload { query_id: "q-live", results: [QueryResultEntry { key: "c", value: Map([(String(Utf8String { s: Ok("v") }), Integer(PosInt(3)))]) }, QueryResultEntry { key: "d", value: Map([(String(Utf8String { s: Ok("v") }), Integer(PosInt(4)))]) }], next_cursor: None, has_more: None, cursor_status: Some(Valid), merkle_root_hash: None, error: None, code: None, watermark: None, own_stamps: None }
test result: FAILED. 7 passed; 1 failed; 0 ignored; 0 measured; 3438 filtered out; finished in 0.14s
```

## `G3-M6a`

```
### Mutant M6a (SPEC-452c2 G3), base commit 3eba5434
## Diff
diff --git a/packages/server-rust/src/service/domain/query.rs b/packages/server-rust/src/service/domain/query.rs
index e0364e28..4f579aab 100644
--- a/packages/server-rust/src/service/domain/query.rs
+++ b/packages/server-rust/src/service/domain/query.rs
@@ -992,7 +992,7 @@ impl QueryRegistry {
             let matches = new_value.is_some_and(|v| matches_query(&sub.query, v));
             if sub
                 .delta_buffer
-                .route(key, new_record, matches, own.as_deref())
+                .route(key, new_record, matches, None)
             {
                 continue;
             }

## Command
cargo test --release -p topgun-server --lib -- tg_live_008 delta_buffer

## Result (exit 101)
test query::delta_buffer::tests::a_none_event_is_recorded_and_replaces_an_earlier_value ... ok
test query::delta_buffer::tests::a_sealed_buffer_owns_every_write_and_records_none ... ok
test query::delta_buffer::tests::the_bound_counts_distinct_keys_of_any_event_kind ... ok
test query::delta_buffer::tests::the_last_arrival_of_a_key_wins_whatever_its_stamp ... ok
test query::delta_buffer::tests::close_with_live_reopens_the_live_path ... ok
test query::delta_buffer::tests::a_key_keeps_the_highest_own_stamp_routed_while_active ... ok
test bootstrap::tests::tg_live_008_query_service_mints_from_the_write_admission_clock ... ok
test service::domain::query::tests::tg_live_008_a_one_shot_answer_carries_no_watermark ... ok
test service::domain::query::tests::tg_live_008_a_subscribe_watermark_is_minted_before_its_fence ... ok
test service::domain::query::tests::tg_live_008_a_cursored_live_snapshot_carries_a_watermark ... ok
test service::domain::query::tests::tg_live_008_an_empty_live_snapshot_carries_a_watermark ... ok
test service::domain::query::tests::tg_live_008_a_writer_stream_marked_by_a_stage_overflow_is_covered_by_its_resnapshot ... ok
test service::domain::query::tests::tg_live_008_an_own_write_captured_above_the_watermark_is_in_own_stamps ... FAILED
test service::domain::query::tests::tg_live_008_a_writer_stream_marked_by_a_failed_encode_is_covered_by_its_resnapshot ... ok
test service::domain::query::tests::tg_live_008_a_resnapshot_watermark_is_minted_before_its_fence ... ok
test service::domain::query::tests::tg_live_008_a_subscribe_overflow_pair_leads_without_a_watermark ... ok
test service::domain::query::tests::tg_live_008_a_marked_writer_stream_whose_resnapshot_overflows_is_covered_by_the_resubscribe ... ok
test service::domain::query::tests::tg_live_008_every_non_success_live_answer_sets_code_and_no_watermark ... ok
thread 'service::domain::query::tests::tg_live_008_an_own_write_captured_above_the_watermark_is_in_own_stamps' (48610346) panicked at packages/server-rust/src/service/domain/query.rs:11230:9:
failures:
test result: FAILED. 17 passed; 1 failed; 0 ignored; 0 measured; 3433 filtered out; finished in 0.21s
```

## `G3-M6b`

```
### Mutant M6b (SPEC-452c2 G3), base commit 3eba5434
## Diff
diff --git a/packages/server-rust/src/query/delta_buffer.rs b/packages/server-rust/src/query/delta_buffer.rs
index 16b6b27d..4d1adfdb 100644
--- a/packages/server-rust/src/query/delta_buffer.rs
+++ b/packages/server-rust/src/query/delta_buffer.rs
@@ -169,12 +169,7 @@ impl DeltaBuffer {
             inner.entries.clear();
             return true;
         }
-        let own = inner
-            .entries
-            .get(key)
-            .and_then(|prev| prev.own.as_ref())
-            .max(own)
-            .cloned();
+        let own = own.cloned();
         inner.entries.insert(
             key.to_string(),
             DeltaEntry {

## Command
cargo test --release -p topgun-server --lib -- tg_live_008 delta_buffer

## Result (exit 101)
test query::delta_buffer::tests::the_bound_counts_distinct_keys_of_any_event_kind ... ok
test query::delta_buffer::tests::close_with_live_reopens_the_live_path ... ok
test query::delta_buffer::tests::a_none_event_is_recorded_and_replaces_an_earlier_value ... ok
test query::delta_buffer::tests::the_last_arrival_of_a_key_wins_whatever_its_stamp ... ok
test query::delta_buffer::tests::a_sealed_buffer_owns_every_write_and_records_none ... ok
test query::delta_buffer::tests::a_key_keeps_the_highest_own_stamp_routed_while_active ... FAILED
test bootstrap::tests::tg_live_008_query_service_mints_from_the_write_admission_clock ... ok
test service::domain::query::tests::tg_live_008_a_one_shot_answer_carries_no_watermark ... ok
test service::domain::query::tests::tg_live_008_a_writer_stream_marked_by_a_failed_encode_is_covered_by_its_resnapshot ... ok
test service::domain::query::tests::tg_live_008_a_subscribe_watermark_is_minted_before_its_fence ... ok
test service::domain::query::tests::tg_live_008_a_cursored_live_snapshot_carries_a_watermark ... ok
test service::domain::query::tests::tg_live_008_a_writer_stream_marked_by_a_stage_overflow_is_covered_by_its_resnapshot ... ok
test service::domain::query::tests::tg_live_008_an_empty_live_snapshot_carries_a_watermark ... ok
test service::domain::query::tests::tg_live_008_an_own_write_captured_above_the_watermark_is_in_own_stamps ... FAILED
test service::domain::query::tests::tg_live_008_a_resnapshot_watermark_is_minted_before_its_fence ... ok
test service::domain::query::tests::tg_live_008_a_subscribe_overflow_pair_leads_without_a_watermark ... ok
test service::domain::query::tests::tg_live_008_a_marked_writer_stream_whose_resnapshot_overflows_is_covered_by_the_resubscribe ... ok
test service::domain::query::tests::tg_live_008_every_non_success_live_answer_sets_code_and_no_watermark ... ok
thread 'query::delta_buffer::tests::a_key_keeps_the_highest_own_stamp_routed_while_active' (48687062) panicked at packages/server-rust/src/query/delta_buffer.rs:293:9:
thread 'service::domain::query::tests::tg_live_008_an_own_write_captured_above_the_watermark_is_in_own_stamps' (48687227) panicked at packages/server-rust/src/service/domain/query.rs:11230:9:
test result: FAILED. 16 passed; 2 failed; 0 ignored; 0 measured; 3433 filtered out; finished in 0.20s
```

## `G3-M6c`

```
### Mutant M6c (SPEC-452c2 G3), base commit 3eba5434
## Diff
diff --git a/packages/server-rust/src/service/domain/query.rs b/packages/server-rust/src/service/domain/query.rs
index e0364e28..35dd70a0 100644
--- a/packages/server-rust/src/service/domain/query.rs
+++ b/packages/server-rust/src/service/domain/query.rs
@@ -2855,8 +2855,6 @@ impl QueryService {
             Some(&sub.live_window),
         );
         drop(scan_permit);
-        let mut snapshot = snapshot;
-        snapshot.watermark = self.mint_watermark();
         // 7. Every write the scan read is delivered, or captured.
         self.query_registry.fence_lanes().await;
         // 8. The close.

## Command
cargo test --release -p topgun-server --lib -- tg_live_008 delta_buffer

## Result (exit 101)
test query::delta_buffer::tests::a_none_event_is_recorded_and_replaces_an_earlier_value ... ok
test query::delta_buffer::tests::the_bound_counts_distinct_keys_of_any_event_kind ... ok
test query::delta_buffer::tests::a_sealed_buffer_owns_every_write_and_records_none ... ok
test query::delta_buffer::tests::close_with_live_reopens_the_live_path ... ok
test query::delta_buffer::tests::the_last_arrival_of_a_key_wins_whatever_its_stamp ... ok
test query::delta_buffer::tests::a_key_keeps_the_highest_own_stamp_routed_while_active ... ok
test service::domain::query::tests::tg_live_008_a_one_shot_answer_carries_no_watermark ... ok
test bootstrap::tests::tg_live_008_query_service_mints_from_the_write_admission_clock ... ok
test service::domain::query::tests::tg_live_008_a_cursored_live_snapshot_carries_a_watermark ... ok
test service::domain::query::tests::tg_live_008_a_subscribe_watermark_is_minted_before_its_fence ... ok
test service::domain::query::tests::tg_live_008_a_writer_stream_marked_by_a_stage_overflow_is_covered_by_its_resnapshot ... FAILED
test service::domain::query::tests::tg_live_008_a_writer_stream_marked_by_a_failed_encode_is_covered_by_its_resnapshot ... FAILED
test service::domain::query::tests::tg_live_008_an_empty_live_snapshot_carries_a_watermark ... ok
test service::domain::query::tests::tg_live_008_an_own_write_captured_above_the_watermark_is_in_own_stamps ... ok
test service::domain::query::tests::tg_live_008_a_resnapshot_watermark_is_minted_before_its_fence ... FAILED
test service::domain::query::tests::tg_live_008_a_subscribe_overflow_pair_leads_without_a_watermark ... ok
test service::domain::query::tests::tg_live_008_a_marked_writer_stream_whose_resnapshot_overflows_is_covered_by_the_resubscribe ... ok
test service::domain::query::tests::tg_live_008_every_non_success_live_answer_sets_code_and_no_watermark ... ok
thread 'service::domain::query::tests::tg_live_008_a_writer_stream_marked_by_a_stage_overflow_is_covered_by_its_resnapshot' (48749846) panicked at packages/server-rust/src/service/domain/query.rs:11316:14:
thread 'service::domain::query::tests::tg_live_008_a_writer_stream_marked_by_a_failed_encode_is_covered_by_its_resnapshot' (48749842) panicked at packages/server-rust/src/service/domain/query.rs:11316:14:
thread 'service::domain::query::tests::tg_live_008_a_resnapshot_watermark_is_minted_before_its_fence' (48749831) panicked at packages/server-rust/src/service/domain/query.rs:10862:14:
failures:
test result: FAILED. 15 passed; 3 failed; 0 ignored; 0 measured; 3433 filtered out; finished in 0.22s
```

## `G3-M6d`

```
### Mutant M6d (SPEC-452c2 G3), base commit 3eba5434
## Diff
diff --git a/packages/server-rust/src/service/domain/query.rs b/packages/server-rust/src/service/domain/query.rs
index e0364e28..9c8c7416 100644
--- a/packages/server-rust/src/service/domain/query.rs
+++ b/packages/server-rust/src/service/domain/query.rs
@@ -2810,6 +2810,7 @@ impl QueryService {
         handle: &Arc<ConnectionHandle>,
         sub: &Arc<QuerySubscription>,
     ) -> ResnapshotOutcome {
+        let early_watermark = self.mint_watermark();
         // 1. A slot for the frame, waited for as long as the connection lives.
         let permit = tokio::select! {
             permit = handle.tx.reserve() => match permit {
@@ -2856,7 +2857,7 @@ impl QueryService {
         );
         drop(scan_permit);
         let mut snapshot = snapshot;
-        snapshot.watermark = self.mint_watermark();
+        snapshot.watermark = early_watermark;
         // 7. Every write the scan read is delivered, or captured.
         self.query_registry.fence_lanes().await;
         // 8. The close.

## Command
cargo test --release -p topgun-server --lib -- tg_live_008 delta_buffer

## Result (exit 101)
test query::delta_buffer::tests::a_none_event_is_recorded_and_replaces_an_earlier_value ... ok
test query::delta_buffer::tests::the_bound_counts_distinct_keys_of_any_event_kind ... ok
test query::delta_buffer::tests::a_sealed_buffer_owns_every_write_and_records_none ... ok
test query::delta_buffer::tests::the_last_arrival_of_a_key_wins_whatever_its_stamp ... ok
test query::delta_buffer::tests::close_with_live_reopens_the_live_path ... ok
test query::delta_buffer::tests::a_key_keeps_the_highest_own_stamp_routed_while_active ... ok
test bootstrap::tests::tg_live_008_query_service_mints_from_the_write_admission_clock ... ok
test service::domain::query::tests::tg_live_008_a_subscribe_watermark_is_minted_before_its_fence ... ok
test service::domain::query::tests::tg_live_008_a_one_shot_answer_carries_no_watermark ... ok
test service::domain::query::tests::tg_live_008_a_cursored_live_snapshot_carries_a_watermark ... ok
test service::domain::query::tests::tg_live_008_a_writer_stream_marked_by_a_stage_overflow_is_covered_by_its_resnapshot ... FAILED
test service::domain::query::tests::tg_live_008_a_writer_stream_marked_by_a_failed_encode_is_covered_by_its_resnapshot ... FAILED
test service::domain::query::tests::tg_live_008_an_empty_live_snapshot_carries_a_watermark ... ok
test service::domain::query::tests::tg_live_008_an_own_write_captured_above_the_watermark_is_in_own_stamps ... ok
test service::domain::query::tests::tg_live_008_a_resnapshot_watermark_is_minted_before_its_fence ... FAILED
test service::domain::query::tests::tg_live_008_a_subscribe_overflow_pair_leads_without_a_watermark ... ok
test service::domain::query::tests::tg_live_008_a_marked_writer_stream_whose_resnapshot_overflows_is_covered_by_the_resubscribe ... ok
test service::domain::query::tests::tg_live_008_every_non_success_live_answer_sets_code_and_no_watermark ... ok
thread 'service::domain::query::tests::tg_live_008_a_writer_stream_marked_by_a_stage_overflow_is_covered_by_its_resnapshot' (48834891) panicked at packages/server-rust/src/service/domain/query.rs:11320:9:
thread 'service::domain::query::tests::tg_live_008_a_writer_stream_marked_by_a_failed_encode_is_covered_by_its_resnapshot' (48834888) panicked at packages/server-rust/src/service/domain/query.rs:11320:9:
thread 'service::domain::query::tests::tg_live_008_a_resnapshot_watermark_is_minted_before_its_fence' (48834874) panicked at packages/server-rust/src/service/domain/query.rs:10868:13:
failures:
test result: FAILED. 15 passed; 3 failed; 0 ignored; 0 measured; 3433 filtered out; finished in 0.21s
```

## `G4-M10b`

```
### G4-M10b: watermark serialized as null when absent (AC10)
## diff (applied uncommitted to the test commit, restored after)
diff --git a/packages/core-rust/src/messages/query.rs b/packages/core-rust/src/messages/query.rs
index ce56f285..a389d4ed 100644
--- a/packages/core-rust/src/messages/query.rs
+++ b/packages/core-rust/src/messages/query.rs
@@ -144,7 +144,7 @@ pub struct QueryRespPayload {
     /// `code`; `None` is not written, so a frame without it is byte-identical
     /// to one encoded before the field existed, and a frame of an older sender
     /// decodes to `None`.
-    #[serde(skip_serializing_if = "Option::is_none", default)]
+    #[serde(default)]
     pub watermark: Option<Timestamp>,
     /// The connection's own writes the snapshot captured while it was being
     /// built, one entry per key with the highest own stamp captured, sorted by
## command
cargo test -p topgun-core --lib messages::query
## result (red)
test messages::query::tests::query_resp_without_the_new_fields_is_byte_identical_to_the_older_encoding ... FAILED
thread 'messages::query::tests::query_resp_without_the_new_fields_is_byte_identical_to_the_older_encoding' (49160950) panicked at packages/core-rust/src/messages/query.rs:587:13:
  left: [130, 164, 116, 121, 112, 101, 170, 81, 85, 69, 82, 89, 95, 82, 69, 83, 80, 167, 112, 97, 121, 108, 111, 97, 100, 134, 167, 113, 117, 101, 114, 121, 73, 100, 163, 113, 45, 49, 167, 114, 101, 115, 117, 108, 116, 115, 145, 130, 163, 107, 101, 121, 161, 107, 165, 118, 97, 108, 117, 101, 129, 161, 118, 1, 170, 110, 101, 120, 116, 67, 117, 114, 115, 111, 114, 161, 99, 167, 104, 97, 115, 77, 111, 114, 101, 195, 174, 109, 101, 114, 107, 108, 101, 82, 111, 111, 116, 72, 97, 115, 104, 7, 169, 119, 97, 116, 101, 114, 109, 97, 114, 107, 192]
 right: [130, 164, 116, 121, 112, 101, 170, 81, 85, 69, 82, 89, 95, 82, 69, 83, 80, 167, 112, 97, 121, 108, 111, 97, 100, 133, 167, 113, 117, 101, 114, 121, 73, 100, 163, 113, 45, 49, 167, 114, 101, 115, 117, 108, 116, 115, 145, 130, 163, 107, 101, 121, 161, 107, 165, 118, 97, 108, 117, 101, 129, 161, 118, 1, 170, 110, 101, 120, 116, 67, 117, 114, 115, 111, 114, 161, 99, 167, 104, 97, 115, 77, 111, 114, 101, 195, 174, 109, 101, 114, 107, 108, 101, 82, 111, 111, 116, 72, 97, 115, 104, 7]
test result: FAILED. 25 passed; 1 failed; 0 ignored; 0 measured; 548 filtered out; finished in 0.01s
```

## `G4-R10e-strict`

```
### G4-R10e-strict: QueryRespPayloadSchema made .strict() (refuses unknown fields)
## Diff
diff --git a/packages/core/src/schemas/query-schemas.ts b/packages/core/src/schemas/query-schemas.ts
index e089ad01..a99d76ce 100644
--- a/packages/core/src/schemas/query-schemas.ts
+++ b/packages/core/src/schemas/query-schemas.ts
@@ -45,7 +45,7 @@ export const QueryRespPayloadSchema = z.object({
   // query or could not deliver every change. Absent on success.
   error: z.string().optional(),
   code: z.string().optional(),
-});
+}).strict();
 export type QueryRespPayload = z.infer<typeof QueryRespPayloadSchema>;
 
 export const QueryRespMessageSchema = z.object({
## Command
pnpm --filter @topgunbuild/core build && pnpm --filter @topgunbuild/client exec jest src/__tests__/QueryManager.confirmCompat.test.ts
## Result
    ✓ (a) a confirm LEAVE of a key the handle does not hold changes nothing (4 ms)
    ✓ (b) a confirm folded to UPDATE with a deep-equal value changes nothing (1 ms)
    ✓ (e) the schema accepts a confirm frame and an own stamped REMOVE frame (2 ms)
    ✓ (c) a snapshot with watermark and ownStamps gives the rows and events of one without (1 ms)
    ✕ (e) the schema accepts a snapshot with watermark and ownStamps (4 ms)
    ✓ a stamped frame decodes to the payload of the same frame without its stamp
    Expected: true
    Received: false
Tests:       1 failed, 5 passed, 6 total
```

## `G4-R10c-ownrows`

```
### G4-R10c-ownrows: client drops the rows a snapshot names in ownStamps
## Diff
diff --git a/packages/client/src/sync/QueryManager.ts b/packages/client/src/sync/QueryManager.ts
index 00638825..24050a89 100644
--- a/packages/client/src/sync/QueryManager.ts
+++ b/packages/client/src/sync/QueryManager.ts
@@ -310,7 +310,10 @@ export class QueryManager implements IQueryManager {
       query.clearServerError();
     }
 
-    const { results, nextCursor, hasMore, cursorStatus, merkleRootHash } = payload;
+    const { nextCursor, hasMore, cursorStatus, merkleRootHash } = payload;
+    // eslint-disable-next-line @typescript-eslint/no-explicit-any
+    const own = new Set(((payload as any).ownStamps ?? []).map((s: any) => s.key));
+    const results = payload.results.filter((r) => !own.has(r.key));
     query.onResult(results, 'server', merkleRootHash);
     query.updatePaginationInfo({ nextCursor, hasMore, cursorStatus });
   }
## Command
pnpm --filter @topgunbuild/core build && pnpm --filter @topgunbuild/client exec jest src/__tests__/QueryManager.confirmCompat.test.ts
## Result
    ✓ (a) a confirm LEAVE of a key the handle does not hold changes nothing (4 ms)
    ✓ (b) a confirm folded to UPDATE with a deep-equal value changes nothing (3 ms)
    ✓ (e) the schema accepts a confirm frame and an own stamped REMOVE frame (2 ms)
    ✕ (c) a snapshot with watermark and ownStamps gives the rows and events of one without (4 ms)
    ✓ (e) the schema accepts a snapshot with watermark and ownStamps (1 ms)
    ✓ a stamped frame decodes to the payload of the same frame without its stamp (1 ms)
    - Expected  - 21
    + Received  +  0
    -       "key": "k",
    -       "timestamp": 1797778146926,
    -       "type": "add",
    -       "value": Object {
    -         "v": "x",
    -       },
    -     },
    -     Object {
    -           "key": "k",
    -           "timestamp": 1797778146926,
    -           "type": "add",
    -           "value": Object {
```

## `G4-AC11-base`

```
### AC11-base: own-write-confirm.test.ts against a release binary (AC11), test head 168f8b22 + uncommitted arms
## Binary: built from 708af449 (base, before the snapshot watermark)
## Command (up to 1 runs, stopping at the first red)
RUST_SERVER_BINARY=<binary> pnpm exec jest --config tests/integration-rust/jest.config.js tests/integration-rust/own-write-confirm.test.ts --runInBand --forceExit
## Result
run 1: RED
    ✓ an own PUT reaches each live query of the writer once, stamped; the observer gets what it got before (832 ms)
    ✓ an own REMOVE is stamped on the writer's queries and unstamped on the observer's (816 ms)
    ✓ an HTTP /sync REMOVE confirms nothing, also to a connection of its principal (651 ms)
    ✕ a live snapshot of an empty map, and one a filter leaves empty, carries a watermark (107 ms)
    ✕ subscribes racing the writer's own writes end each own write by a stamped frame or a covering snapshot (3931 ms)
    Expected: {"counter": Any<Number>, "millis": Any<Number>, "nodeId": Any<String>}
    Received: undefined
    - Expected  -  1
    + Received  + 12
    - Array []
    + Array [
    +   "race-23: nothing ends own op 0-86 of k30",
    +   "race-23: nothing ends own op 0-87 of k31",
    +   "race-23: nothing ends own op 0-96 of k32",
    +   "race-23: nothing ends own op 0-97 of k33",
    +   "race-23: nothing ends own op 0-98 of k34",
    +   "race-23: nothing ends own op 0-99 of k35",
    +   "race-23: nothing ends own op 0-206 of k30",
    +   "race-23: nothing ends own op 0-207 of k31",
    +   "race-23: nothing ends own op 0-216 of k32",
    +   "race-23: nothing ends own op 0-217 of k33",
    + ]
Tests:       2 failed, 3 passed, 5 total
```

## `G4-AC11-M5a`

```
### AC11-M5a: own-write-confirm.test.ts against a release binary (AC11), test head 168f8b22 + uncommitted arms
## Diff built into the binary
diff --git a/packages/server-rust/src/service/domain/query.rs b/packages/server-rust/src/service/domain/query.rs
index d5b528eb..2bc45e5a 100644
--- a/packages/server-rust/src/service/domain/query.rs
+++ b/packages/server-rust/src/service/domain/query.rs
@@ -2519,8 +2519,6 @@ impl QueryService {
             ))));
         };
 
-        let mut snapshot = snapshot;
-        snapshot.watermark = self.mint_watermark();
         // Every write the scan read took its lane ticket before its apply: once
         // the fence passes, each is delivered, and captured if its delivery ran
         // while the buffer was open, so no queued older value of a key can be
@@ -2529,6 +2527,8 @@ impl QueryService {
         #[cfg(test)]
         self.query_registry
             .probe(&map_name, Step::Fenced, &query_id);
+        let mut snapshot = snapshot;
+        snapshot.watermark = self.mint_watermark();
 
         let closed = self.deliver_live_snapshot(
             snapshot,

## Command (up to 5 runs, stopping at the first red)
RUST_SERVER_BINARY=<binary> pnpm exec jest --config tests/integration-rust/jest.config.js tests/integration-rust/own-write-confirm.test.ts --runInBand --forceExit
## Result
run 1: green (Tests:       5 passed, 5 total)
run 2: green (Tests:       5 passed, 5 total)
run 3: green (Tests:       5 passed, 5 total)
run 4: RED
    ✓ an own PUT reaches each live query of the writer once, stamped; the observer gets what it got before (824 ms)
    ✓ an own REMOVE is stamped on the writer's queries and unstamped on the observer's (794 ms)
    ✓ an HTTP /sync REMOVE confirms nothing, also to a connection of its principal (650 ms)
    ✓ a live snapshot of an empty map, and one a filter leaves empty, carries a watermark (106 ms)
    ✕ subscribes racing the writer's own writes end each own write by a stamped frame or a covering snapshot (4317 ms)
    - Expected  - 1
    + Received  + 4
    - Array []
    + Array [
    +   "race-8: own op 0-589 of k37 ends on 1-570",
    +   "race-8: own op 0-590 of k38 ends on 1-571",
    + ]
Tests:       1 failed, 4 passed, 5 total
```

## `G4-AC11-M6a`

```
### AC11-M6a: own-write-confirm.test.ts against a release binary (AC11), test head 168f8b22 + uncommitted arms
## Diff built into the binary
diff --git a/packages/server-rust/src/service/domain/query.rs b/packages/server-rust/src/service/domain/query.rs
index e0364e28..4f579aab 100644
--- a/packages/server-rust/src/service/domain/query.rs
+++ b/packages/server-rust/src/service/domain/query.rs
@@ -992,7 +992,7 @@ impl QueryRegistry {
             let matches = new_value.is_some_and(|v| matches_query(&sub.query, v));
             if sub
                 .delta_buffer
-                .route(key, new_record, matches, own.as_deref())
+                .route(key, new_record, matches, None)
             {
                 continue;
             }

## Command (up to 5 runs, stopping at the first red)
RUST_SERVER_BINARY=<binary> pnpm exec jest --config tests/integration-rust/jest.config.js tests/integration-rust/own-write-confirm.test.ts --runInBand --forceExit
## Result
run 1: green (Tests:       5 passed, 5 total)
run 2: green (Tests:       5 passed, 5 total)
run 3: green (Tests:       5 passed, 5 total)
run 4: green (Tests:       5 passed, 5 total)
run 5: green (Tests:       5 passed, 5 total)
```

## `G4-AC12-M6a`

```
### AC12-M6a applied to AC12 (sim_own_confirm.rs), head cc66e914
## Diff (uncommitted, restored after)
diff --git a/packages/server-rust/src/service/domain/query.rs b/packages/server-rust/src/service/domain/query.rs
index e0364e28..4f579aab 100644
--- a/packages/server-rust/src/service/domain/query.rs
+++ b/packages/server-rust/src/service/domain/query.rs
@@ -992,7 +992,7 @@ impl QueryRegistry {
             let matches = new_value.is_some_and(|v| matches_query(&sub.query, v));
             if sub
                 .delta_buffer
-                .route(key, new_record, matches, own.as_deref())
+                .route(key, new_record, matches, None)
             {
                 continue;
             }
## Command (repeated up to 10 times, stopping at the first red run)
cargo test --profile ci-sim --features simulation -p topgun-server --test sim_own_confirm
## Result
run 1: RED
test sim_a_writer_subscribing_during_its_own_writes_ends_each_by_a_frame_or_its_snapshot ... FAILED
thread 'sim_a_writer_subscribing_during_its_own_writes_ends_each_by_a_frame_or_its_snapshot' (49241110) panicked at packages/server-rust/tests/sim_own_confirm.rs:447:9:
iteration 0: no frame of live ends the own op w-0-b-0 of k0 stamped Timestamp { millis: 1797774305194, counter: 1, node_id: "sim-node-0" } (14 ops not ended)
test result: FAILED. 2 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.89s
## restored: packages/server-rust/src clean
```

## `G4-AC12-M5a`

```
### AC12-M5a applied to AC12 (sim_own_confirm.rs), head cc66e914
## Diff (uncommitted, restored after)
diff --git a/packages/server-rust/src/service/domain/query.rs b/packages/server-rust/src/service/domain/query.rs
index e0364e28..feea69dc 100644
--- a/packages/server-rust/src/service/domain/query.rs
+++ b/packages/server-rust/src/service/domain/query.rs
@@ -2535,8 +2535,6 @@ impl QueryService {
             ))));
         };
 
-        let mut snapshot = snapshot;
-        snapshot.watermark = self.mint_watermark();
         // Every write the scan read took its lane ticket before its apply: once
         // the fence passes, each is delivered, and captured if its delivery ran
         // while the buffer was open, so no queued older value of a key can be
@@ -2545,6 +2543,8 @@ impl QueryService {
         #[cfg(test)]
         self.query_registry
             .probe(&map_name, Step::Fenced, &query_id);
+        let mut snapshot = snapshot;
+        snapshot.watermark = self.mint_watermark();
 
         let closed = self.deliver_live_snapshot(
             snapshot,
## Command (repeated up to 20 times, stopping at the first red run)
cargo test --profile ci-sim --features simulation -p topgun-server --test sim_own_confirm
## Result
run 1: RED
test sim_a_writer_subscribing_during_its_own_writes_ends_each_by_a_frame_or_its_snapshot ... FAILED
thread 'sim_a_writer_subscribing_during_its_own_writes_ends_each_by_a_frame_or_its_snapshot' (49248952) panicked at packages/server-rust/tests/sim_own_confirm.rs:378:9:
iteration 0: the own op w-0-c-3 of k3 stamped Timestamp { millis: 1797775715264, counter: 14, node_id: "sim-node-0" } ends on the older row x-0-c-3 stamped Timestamp { millis: 1797775715264, counter: 0, node_id: "sim-node-0" }
test result: FAILED. 2 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.83s
## restored: packages/server-rust/src clean
```

## `G4-AC12-M6c`

```
### AC12-M6c applied to AC12 (sim_own_confirm.rs), head cc66e914
## Diff (uncommitted, restored after)
diff --git a/packages/server-rust/src/service/domain/query.rs b/packages/server-rust/src/service/domain/query.rs
index e0364e28..35dd70a0 100644
--- a/packages/server-rust/src/service/domain/query.rs
+++ b/packages/server-rust/src/service/domain/query.rs
@@ -2855,8 +2855,6 @@ impl QueryService {
             Some(&sub.live_window),
         );
         drop(scan_permit);
-        let mut snapshot = snapshot;
-        snapshot.watermark = self.mint_watermark();
         // 7. Every write the scan read is delivered, or captured.
         self.query_registry.fence_lanes().await;
         // 8. The close.
## Command (repeated up to 10 times, stopping at the first red run)
cargo test --profile ci-sim --features simulation -p topgun-server --test sim_own_confirm
## Result
run 1: RED
test sim_a_marked_writer_stream_ends_each_own_op_by_a_frame_or_its_resnapshot ... FAILED
thread 'sim_a_marked_writer_stream_ends_each_own_op_by_a_frame_or_its_resnapshot' (49245205) panicked at packages/server-rust/tests/sim_own_confirm.rs:447:9:
iteration 0: no frame of live ends the own op w-0-0-1 of k1 stamped Timestamp { millis: 1797774599322, counter: 4, node_id: "sim-node-0" } (40044 ops not ended)
test result: FAILED. 2 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.43s
## restored: packages/server-rust/src clean
```
