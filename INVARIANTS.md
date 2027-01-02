# TopGun Invariants Catalog

Every durability/correctness invariant the system relies on, each mapped to the code that
maintains it and the test that enforces it. **An invariant without an enforcing test is marked
`NAKED` with a tracking TODO — visibly, on purpose.** CI (`scripts/check-invariants.sh`) verifies
that every cited enforcing test still exists and that no new entry lands without either a test or
an explicit `NAKED` marker; the gate is "the NAKED count never grows silently", not "zero NAKED".

Conventions: IDs are `TG-<DOMAIN>-<NNN>` (domains: WAL, WB write-behind, OR, LWW, MRK merkle,
EVI eviction, SYNC, NAME map names, KEY per-key writer, DISP dispatch, ENG byte engine, AUTH
authentication, AUTHZ authorization, ENC encryption at rest, READ whole-map reads, IDX scalar
indexes, VEC vector indexes, SRCH searches, TTL record expiry, VAL values, LIVE live queries, QRY queries,
PRED filters, EPH ephemeral class, LOCK named locks, CNT PN counters). Cite the ID
verbatim in code comments and test names. Statuses:
`decided` (holds by design) · `open (SPEC/TODO-nnn)` (not yet true / not yet wired) ·
`aspirational`. Precedent: omnigraph `docs/invariants.md` (structure) — improved here with the
CI check it lacks. Origin: extraction memo 2026-07-16 + SPEC-350/351 closures.

---

### TG-WAL-001: Acked writes are durable under `kill -9` when `WalFsyncPolicy::PerOp` is active

- **Scope:** `WriteBehindDataStore` write path with a WAL bootstrap, `PerOp` policy.
- **Statement:** every write acked `Ok(())` is present after `WalRecovery::run` replays a WAL that
  survived an unclean shutdown (acked-before-crash ⊆ present-after-recovery). Under `PerOp`,
  an append resolves only after an fsync of the node-wide WAL stream that began after its frame
  was written has returned (`TG-WAL-014`); one such fsync covers every frame written before it
  began, whatever their partitions.
- **Maintaining code:** `packages/server-rust/src/storage/wal/log_writer.rs` (the syncer
  publishes the position it fsynced up to; only that publication resolves a `PerOp` append);
  `wal/mod.rs` the append path; `write_behind.rs` append-before-ack path.
- **Enforcing test:** `packages/server-rust/src/storage/crash_safety_proptest.rs` (the file's
  stated oracle is exactly this invariant; real write-behind over a store-mode WAL, SIGKILL
  modeled by killing the runtime that runs them while the store survives, which holds none of
  the acked writes before recovery); `store_mode_tests.rs::a12_under_batched_a_wal_cut_to_its_last_fsync_never_reuses_a_sequence`,
  `a18_a_kill_inside_or_right_after_a_commit_loses_no_acked_write` (a child process aborted
  inside and right after a commit); `batched_replay_tests.rs::c90_crash_loop` (and its 50-kill
  `c90_crash_loop_long`): a child process running write-behind over the store-mode WAL is killed
  with SIGKILL at a seeded moment, every WAL segment is cut back to its last logged fsync, and
  under `PerOp` every acknowledged op is found after the restart unless a later op of its key
  superseded it; `log_writer.rs::r_e_per_op_resolves_only_after_covering_fsync` (64 `PerOp`
  appends over 64 partitions, the syncer's fsync parked: none resolves until it is released, and
  at most two fsyncs make all of them durable).
- **Violation consequence:** silently vanished acked writes after restart — worst CRDT-storage
  class; client re-converges only if its own op-log survived.
- **Discovered by:** SPEC-331/332/333 durability chain.
- **Status:** decided (PerOp). Batched is deliberately weaker — see TG-WAL-002.

### TG-WAL-002: `Batched` (default) fsync loss window is bounded to the group-commit window

- **Scope:** `WalFsyncPolicy::Batched` (production default), over the node-wide WAL stream.
- **Statement:** an append resolves once its frame is written to the stream segment; the syncer
  starts an fsync, when none is running, as soon as 100 frames are unsynced or the oldest unsynced
  frame of the **node** is 10 ms old, and a frame's durable position is published only after the
  fsync that covers it returned. An operating-system crash or a power loss may therefore lose
  acked frames written since the last fsync that began — the window of one node, not of each
  partition (before the stream it was one window per partition, so it can only have shrunk) —
  and NO MORE than that window. A process crash (`kill -9`) loses none of them: they are in the
  page cache. The gap is a documented product trade-off
  (`packages/server-rust/docs/DURABILITY.md`); its BOUND is the invariant.
- **Maintaining code:** `wal/log_writer.rs` — the syncer's start rule (`BATCH_FRAMES`,
  `BATCH_AGE`) and the publication of the fsynced position.
- **Enforcing test:** `log_writer.rs::r_e_batched_window_is_bounded` — with the syncer's
  clock held, 100 unsynced frames start an fsync without the clock moving, one unsynced frame is
  fsynced once it is 10 ms old and not before, and its durable position is published only once
  that fsync returned; `r_e_batched_fsync_rate_is_independent_of_partitions` — 10 000 appends
  over 271 partitions take at most one fsync per 10 ms window plus one per 100 frames, plus one.
- **Not claimed:** how long one fsync takes. The bound is on when an fsync starts; an fsync that
  never returns (a hung device) holds the window open, and nothing detects it (`TG-WAL-007`). The
  loss itself under a real power loss is not reproduced: `batched_replay_tests.rs::c90_crash_loop`
  cuts the WAL to its last logged fsync under `Batched` and proves no sequence is reused and no
  segment is collected above the engine watermark, but the logged fsync lengths are the loss
  model's input, not an oracle of how much may be lost. On RocksDB a flush pass is committed
  without an engine sync under an attached WAL (`TG-WAL-003`), so a write whose pass was stored
  before its frame was fsynced is lost with the frame on a power loss; the window is not widened
  by that, because the frame was in it.
- **Violation consequence:** an unbounded loss window under the default policy — the documented
  trade-off silently becomes a lie.
- **Discovered by:** extraction pilot audit 2026-07-16; fsync-tier asymmetry noted vs TiKV.
- **Status:** decided, **enforced** (TODO-602 closed for this row by the group-commit tests of
  SPEC-409e; until then the row was NAKED).

### TG-WAL-003: The applied watermark a WAL collection reads is durable before any segment it licenses is unlinked

- **Scope:** segment collection ordering, all policies, of the WAL the server opens
  (`WalWriter::open_over_store`), whose applied watermark the store keeps.
- **Statement:** the applied watermark a WAL collection reads is durable before any segment it
  licenses is unlinked; a crash between them must not lose or corrupt data (collection is
  resumable, replay is filtered by the watermark).
  - *Store mode:* the watermark is the engine row of the WAL partition, committed in the one
    engine batch of the records it covers; that batch need not be durable when its write
    returns. The row is never lower than the row it replaces; the WAL's in-memory copy advances
    only after that commit returned `Ok`. A collection tick and `finish(true)` take the WAL's
    copy and then the store's rows (under the store's commit lock, so only commits that returned
    are seen), then sync the engine unless every returned commit is already covered by a durable
    point, and only then use what they took: every collection bound and every rollback hint
    `finish(true)` writes over a live store is covered by a completed durable point — an engine
    sync that began after the take, or a durable point (a `sync: true` commit or an earlier sync)
    that had already covered every commit returned at the take, in which case no sync runs. A sync that fails collects nothing (`reason="store_sync_failed"`) and, at `finish`,
    writes no hint. A collection tick (every 5 s) limits collection by the engine read taken
    under the store's commit lock before that sync, `min(the WAL's copy, the engine row)`, and
    collects nothing when that read or sync fails or after `finish`. Every segment this binary
    writes is a segment of the node-wide stream, holding frames of any partitions: it is collected
    only once, for **every** partition with a frame in it, that partition's highest sequence in it
    is at or below that partition's bound; stream segments are judged one by one, not as a
    prefix. Segments of the earlier per-partition layouts are collected per partition, as an
    oldest-first prefix. `finish(true)` — the stop that writes the rollback hints — first closes
    the WAL to appends (an append is refused before it is sent, and the writer refuses one sent
    before it saw the close), has the writer seal its active segment fsynced to its end, then
    unlinks every segment whose frames are all covered, against the same bound, and nothing when
    the read or the sync fails or the store is already dropped; with the store dropped (a path the
    server's stop does not take) the hints are still written from the WAL's copy, without a store
    sync. `finish(false)` unlinks and closes nothing; `finish` seals only through that close.
    `wal-collected` (the highest collected sequence of each partition) is durable before the first
    unlink it covers. A segment leaves the WAL's sealed set only once its file is unlinked; a
    stream segment that cannot be unlinked stays, a per-partition one holds back only its own
    partition, and a later tick unlinks it. A stream segment is sealed by the writer once it holds
    8 MiB, by the collection tick asking the writer to rotate it 30 to 35 s after its first frame,
    and by the close at `finish`; it counts as sealed only once the syncer has fsynced it to its
    end. A process never appends to a segment it did not create, so every start begins a new
    stream segment (`TG-ENC-005`). The
    `.applied` files a stop that returns `Ok` writes are rollback hints for older
    binaries, each `min(the WAL's copy, the store's row taken before the sync)`, so at or below
    the durable engine row; with the store dropped, the WAL's copy (also after a drain that did
    not finish);
    this binary reads one only through the import at open, when the WAL directory holds no
    `wal-collected` or the store is `wal_import_pending`, and deletes every one at open.
    On an engine with `unsynced_write_survives_process_crash` (RocksDB, the server's store;
    redb and the in-memory engine do not declare it) and a WAL attached, the pass
    commit and the recovery replay commit are written without a sync; on any other engine,
    `sync: true`. Rows a process left unsynced and a later process reads at a read-write open are
    durable once the open returns (RocksDB: recovery flush, `avoid_flush_during_recovery=false`, pinned
    by `r_a_options_are_the_e2_set_plus_bounded_index`).
- **Maintaining code:** store mode — `wal/mod.rs` `open_over_store`, `mark_applied`, the
  collection tick, `covered_stream_segments`, `write_wal_collected`, `finish`;
  `wal/log_writer.rs` rotation and sealing; `engine_store.rs` `commit` (records and
  `0x20` rows in one batch, a lower row refused, `sync` from the engine's capability and
  `wal_attached`) and `durable_applied_watermarks` (take under
  the commit lock, then sync, then return); `write_behind.rs` the commit plan and its
  settle after `Ok`.
- **Enforcing test:** store mode — `store_mode_tests.rs::a01_a_commit_is_one_engine_write_holding_its_records_and_its_watermark_rows`,
  `a02_a_refused_commit_changes_no_watermark_and_no_pending_sequence`,
  `a06_the_wal_collects_only_up_to_the_durable_watermark_on_its_tick`,
  `a08_the_collected_mark_is_durable_before_the_first_unlink` (also the other direction: moving
  the unlink ahead of the durable `wal-collected` write reddens it, mutation run),
  `a18_a_kill_inside_or_right_after_a_commit_loses_no_acked_write`,
  `a20_a_commit_carrying_a_watermark_below_the_held_row_is_refused_and_writes_nothing`,
  `a21_a_tick_whose_watermark_read_fails_unlinks_nothing_and_the_next_tick_collects`,
  `a22_after_finish_no_tick_unlinks_and_the_tick_task_ends`,
  `a23_a_clean_stop_writes_one_rollback_hint_per_partition_equal_to_the_engine_row`,
  `c09_a_drained_stop_unlinks_every_covered_segment_and_keeps_one_above_the_watermark`,
  `c12_finish_unlinks_below_the_store_read_and_keeps_what_it_cannot_unlink`,
  `batched_replay_tests.rs::c09_a_segment_that_fails_to_unlink_holds_back_only_itself`,
  `batched_replay_tests.rs::c90_crash_loop` (`wal-collected` never above the engine row of a
  partition at any observation across real SIGKILLs, under both policies),
  `crash_safety_proptest.rs::concurrent_compaction_loses_no_acked_write_across_crash` (collection
  ticks racing appends to one partition lose no acked write across a crash),
  `crash_safety_proptest.rs::crash_on_partial_active_segment_recovers_intact_prefix` (a torn
  active segment beside sealed ones is tolerated and every frame below the tear replays);
  take → sync → use, with pass commits written unsynced —
  `durable_collect_tests.rs::ac1_a_tick_syncs_once_after_its_take_and_before_any_unlink_and_only_when_needed`,
  `ac2_every_acknowledged_write_survives_a_lost_engine_tail_on_redb`,
  `ac2_every_acknowledged_write_survives_a_lost_engine_tail_on_whole_batches`,
  `ac3_a_commit_that_lands_during_the_sync_is_not_used_by_that_tick`,
  `ac4_a_failed_sync_unlinks_nothing_is_counted_and_the_next_tick_collects`,
  `ac4_a_broken_engine_sync_is_counted_like_any_other_and_does_not_stop_the_node`,
  `ac5_finish_syncs_once_before_its_first_hint`, `ac5_a_failed_sync_at_finish_writes_no_hint`,
  `ac5_a_hint_is_the_lower_of_the_wal_copy_and_the_store_row`,
  `ac5_hints_after_finish_are_durable_rows_on_redb`,
  `ac5_hints_after_finish_are_durable_rows_on_whole_batches`,
  `ac6_a_slow_sync_does_not_hold_the_runtime_worker`;
  the engine-aware choice, with the store choosing —
  `ac1_on_rocksdb_under_a_wal_passes_are_unsynced_and_a_tick_syncs_once`,
  `ac1_on_redb_under_a_wal_passes_stay_synced`, `ac1_on_rocksdb_without_a_wal_commits_stay_synced`,
  `ac2a_rocksdb_unsynced_passes_survive_a_process_crash` (capability premise and replay
  idempotence only),
  `ac2b_with_the_capability_claimed_a_lost_tail_since_the_last_sync_loses_no_acknowledged_write`,
  `ac2b_prime_with_the_capability_claimed_a_lost_batch_suffix_loses_no_acknowledged_write`,
  `ac2d_the_import_survives_a_power_loss_right_after_the_first_open`,
  `ac2e_rows_a_dead_process_left_unsynced_leave_the_engine_wal_at_the_next_open`; the stream —
  `wal/mod.rs::r_b_collection_unlinks_only_fully_covered_stream_segments`,
  `r_b_finish_keeps_a_stream_segment_the_store_does_not_cover`,
  `log_writer.rs::r_e_rotation_seals_only_after_sync`.
- **Violation consequence:** under-seeded `max_observed_sequence` on restart → sequence reuse →
  recovery filter silently drops frames.
- **Discovered by:** SPEC-330 era; hardened by SPEC-350; crash-point injection proved by SPEC-352.
- **Status:** decided, **enforced** (crash-point injection closed by `a08`, which kills a child
  process at each point of a collection).

### TG-WAL-005: The per-partition applied watermark is prefix-complete across incarnations

- **Scope:** `W(p)` tracker in `write_behind.rs` + `wal/mod.rs` (SPEC-350).
- **Statement:** `W(p) = min(unresolved wal_seq) − 1`; W never advances past a frame that is
  neither applied to the inner store (its commit returned) nor superseded-by-carried-successor;
  the applied rows are made durable before collection or a hint relies on them (`TG-WAL-003`) — including
  across restarts (boot-seeded from `wal.unapplied(p)`); an unseeded partition refuses to
  advance.
- **Maintaining code:** the tracker bundled with `Arc<dyn Wal>` (one struct, cannot diverge);
  boot seeding; unseeded-refuse guard. Store mode: the commit plan of `write_behind.rs` puts a
  partition's row in the commit only when its new value is above the row the store holds — never a
  lower or equal value, so a row cannot regress after a restart resets the tracker.
- **Enforcing test:** store mode — `prefix_watermark_proptest.rs` — restart-crossing proptest
  (`stranded_lower_sequences_survive_only_under_prefix_complete`,
  `boot_seeding_holds_the_watermark_at_the_prior_incarnations_frontier`, each with its live
  scalar-max negative control through the commit plan); both loss-guards — unseeded-refuse
  (`an_unseeded_partition_never_advances_even_with_pending_sequences`) and the seed retry of the
  commit plan (phase B of `an_advance_refuses_while_unseeded_and_retries_the_seed_once_the_wal_read_recovers`)
  — fail with the guard removed (mutation runs). Generatively re-enforced by `wal_harness/cases.rs::ac4_c3_scalar_max_watermark_regression`
  (the C3 scalar-max over-advance through the seam in the commit plan, found from generated
  crash/recover sequences). Store mode —
  `store_mode_tests.rs::a03_a_partition_whose_watermark_moved_by_coalescing_gets_its_row`,
  `a04_an_unseeded_partition_gets_no_row`,
  `a05_the_engine_watermark_never_decreases_across_commits_and_restarts`,
  `batched_replay_tests.rs::c90_crash_loop` (the engine row of every partition never decreases
  across SIGKILLed incarnations, and no sequence at or below it, or of a frame left in the WAL, is
  handed out again).
- **Violation consequence:** the SPEC-350 headline defect — acked writes of one key silently
  dropped from replay because another key's flush advanced a scalar watermark past them.
- **Discovered by:** SPEC-349 Audit v2 (three independent derivations).
- **Status:** decided, **enforced**.

### TG-WAL-006: WAL re-replay is merge-idempotent for `RecordValue::Lww` (enforced, LWW-scoped)

- **Superseded by `TG-WAL-015`.** This entry stated an HLC gate: `prepare_entry` read the stored
  value and discarded an LWW frame whose HLC timestamp was strictly lower. That gate is deleted.
  Replay now discards a frame of every kind, LWW included, at or below its key's stored record
  version, the WAL sequence of the newest write the stored state reflects (`TG-WAL-015`); the HLC
  of a stored value is no longer read on replay. The ID is kept so that earlier citations resolve.
- **Enforcing test:** the rewritten cases of `TG-WAL-015`:
  `wal/mod.rs::tests::replay_version_gate_discards_a_frame_at_or_below_the_version_isolated`,
  `::replay_version_gate_covers_or_crosskind_and_legacy_frames`, and the harness value-equality case
  `wal_harness::cases::ac4_5_replay_clobber_caught_by_value_equality_oracle` (its defect mode turns
  the version gate off).
- **Discovered by:** SPEC-350 execution (AC4(b) honest-unmet escalation); closed by SPEC-353;
  superseded by SPEC-419.
- **Status:** superseded by `TG-WAL-015`.

### TG-WAL-007: WAL write-path failures fail-stop through one abort-based mechanism

- **Scope:** `wal_fail_stop(tier, ctx) -> !`; Err taxonomy (P)/(A)/(B).
- **Statement:** (P) sealed-target = programming bug → abort; (A) pre-frame errors (encode/open,
  bytes provably not in segment) → rollback of the frameless seq only; (B) write/fsync errors
  (frame possibly in segment) → abort, never retry the fsync (fsyncgate: PostgreSQL 2018, TiKV).
  Tier (B) holds under **every** fsync policy: a failed write or fsync of the WAL stream — the
  `batched` syncer's included, which before the stream only logged and continued — logs one
  `ERROR` line, `WAL fail-stop: unrecoverable condition, terminating process` (`tier=B`, `ctx`
  naming what failed), and aborts the process (exit 134), and no append resolves `Ok` after it.
  So does a panic of the writer thread, and a writer that makes no progress for 30 s while a
  submission waits. Discrimination is STRUCTURAL (pre-checks), never parsed from error content.
  Abort survives the workspace's `panic = "abort"` prohibition and tokio unwind containment.
- **Maintaining code:** `wal/mod.rs` pre-check seam + `wal_fail_stop` (`#[cfg(test)]` seam panics
  for observability); `wal/log_writer.rs` the writer's and the syncer's failure arms, the
  writer's panic guard and its no-progress bound.
  An append to a WAL that `finish(true)` has closed is a tier (A) case: refused before a byte is
  written or a frame index is taken, never acknowledged.
- **Enforcing test:** `prefix_watermark_proptest.rs::a_pre_frame_append_failure_removes_only_the_frameless_sequence_from_add`
  (+ `_from_remove` twin) and `::a_post_frame_append_failure_fail_stops_at_tier_b_without_rolling_back`
  — the (c1)/(c2) inverted pair (frameless removed / frame-backed NOT removed, loss-class guard);
  the closed WAL, `c10_an_append_after_finish_is_refused_and_touches_no_file`; the stream,
  `log_writer.rs::r_e_batched_fsync_error_fail_stops` (a failed fsync of the syncer is tier (B)
  under `batched` and under `per_op`, and no append resolves `Ok` after it),
  `r_e_no_progress_fail_stops`, `r_e_a_panicked_writer_fail_stops`.
- **Not claimed:** a fail-stop on a really full disk or a really failing device — every test
  injects the failure; an fsync that never returns, which stalls the syncer and is detected by
  nothing (the writer's no-progress bound watches the writer, not the syncer).
- **Violation consequence:** continuing on a broken WAL (silent corruption) or rolling back
  frame-backed seqs (the AC2(c2) resurrection defect).
- **Discovered by:** SPEC-350 Audits v10–v12.
- **Status:** decided, **enforced**.

### TG-WAL-008: The stalled-watermark alarm classifies two ways and never fires on correct code

- **Scope:** TrackerLeak vs AbandonedWrite classifier + two-sample confirmation.
- **Statement:** `TrackerLeak` (code bug) fires only for a Live seq absent from BOTH queue and
  in-flight registry on TWO independent samples separated by the derived re-confirm delay;
  a hung store/disk classifies `AbandonedWrite`; a transient ownerless window (resolve between
  samples) fires nothing.
- **Maintaining code:** classifier in `write_behind.rs`; `max(bound/60, floor)` derived delay.
- **Enforcing test:** `prefix_watermark_proptest.rs::a_hung_inner_store_is_an_abandoned_write_not_a_leak`
  and `::a_boot_unreplayed_sequence_is_an_abandoned_write_not_a_leak` (classifier matrix by
  scrape, commit `b3e0e89b`) incl. the transient-window negative control (AC3(a)(viii)).
- **Violation consequence:** operator misdirection — a disk-full incident diagnosed as a code
  bug, or a real leak suppressed.
- **Discovered by:** SPEC-350 Audit v7 (two-class split), v10–v12 (races).
- **Status:** decided, **enforced**.

### TG-WAL-009: WAL re-replay is idempotent for `WalOp::Remove` (enforced, Remove-scoped)

- **Superseded by `TG-WAL-015`.** This entry stated that a `WalOp::Remove` replays
  unconditionally, with no gate, and argued from in-order replay of the unapplied window that a
  stale Remove can never delete a strictly newer re-creation; that argument held only for in-order
  replay of the window, not for a frame applied again outside it. Replay now discards a Remove, like every frame kind, at or
  below its key's stored record version, and a Remove above it deletes and stores a `removed`
  version, which discards every older frame of the key (`TG-WAL-015`). Modern Remove frames still
  carry `timestamp: None`; replay does not read it. The ID is kept so that earlier citations
  resolve; the windowing residual below is still true.
- **Windowing residual — structurally absent.** The frameless window existed only because the
  single-key flush method of the data store, removed, made a value durable in the inner store with
  no frame of its own. With the method gone, no path makes a value durable without a frame of its
  own, so the window is **structurally absent** — not "confirmed a no-op by a test". It was a
  WATERMARK/FRAMING concern rather than a Remove-idempotency one, which is why it was never papered
  over with an unsound Remove-replay timestamp gate. Its two directions:
  - **Crash-window direction (TODO-612) — CLOSED.** It was determined a no-op while the method
    existed, by a test that drove the method; the test went with the method, and the window it
    held open has no producer left.
  - **Caller-side direction (TODO-628) — CLOSED by the removal.** The method made the CALLER's
    value durable while resolving the superseded entry's sequences, so a caller passing a value
    that did not subsume a staged `WalOp::Remove` would have lost an acked delete with no crash at
    all. No caller can do that now. Normative for any successor: a single-key flush, if one is
    ever needed,
    takes no value from its caller — it flushes the buffered entry itself — and is designed
    together with its caller.
  - **A refused flush opens no similar window (established by reading the flush pass).** An entry
    the store refuses goes back to its queue with its WAL sequences un-resolved; when a newer
    write of the same key is queued by then, the sequences are carried onto that entry
    (`PartitionQueue::retire_into_queued`). The flush pass never resolves the sequences of an
    entry the store refused, and no longer abandons them either (`TG-WB-009`). Carried
    sequences are resolved when the survivor's commit returned (applied in the inner store; made
    durable before collection relies on it, `TG-WAL-003`), or earlier, when a subsuming write
    coalesces over the survivor (`coalesce_wal_sequences`; holder
    `a_subsuming_write_over_a_survivor_resolves_the_carried_sequences`). The early resolve is
    sound: the subsuming write's own frame is still pending at a higher sequence, so the watermark
    does not pass it. No value becomes durable without a frame of its own.
- **Enforcing test:** the rewritten cases of `TG-WAL-015`:
  `wal/mod.rs::tests::replay_remove_deletes_above_the_version_and_is_discarded_at_or_below_it` and
  the harness case `wal_harness::cases::ac1_ac6_stale_remove_clobber_caught_by_o1_oracle` (its
  defect mode turns the version gate off; O1 `AckedWriteLost` catches the clobber).
- **Discovered by:** SPEC-353 `/xask` (Review v1 flagged the Remove-clobber loss-class, routed to
  TODO-609); SPEC-354 Review v1 caught the unsound gate (an `AckedWriteLost` regression); closed by
  SPEC-354 via a pre-fix `/xask` + a structural non-reachability spike; superseded by SPEC-419.
- **Status:** superseded by `TG-WAL-015`.

### TG-WAL-010: Per-partition WAL sequence assignment is strictly monotone

- **Scope:** `WriteBehindDataStore::assign_wal_sequence` — the single mint point for a mutation's WAL
  sequence — per partition.
- **Statement:** every assigned WAL sequence is drawn from one process-global atomic counter
  (`next_wal_sequence`, a `fetch_add`), so a partition's assigned sequences are a strictly-increasing
  subsequence: no sequence is ever reused, and a later arrival gets a strictly HIGHER sequence than
  an earlier op on the same partition. At open the counter is seeded above every applied watermark,
  the `max_version` row (at least every stored record version) and every retained frame, so a
  sequence assigned after a restart is also above every sequence the store holds — a watermark or a
  record version — even when the WAL ends below a version the store already holds (a `batched`
  power loss, a WAL directory older than the data directory). This is what makes a later write of a
  key carry a sequence above every version stored for it, so the replay gate of `TG-WAL-015` never
  discards it.
- **Maintaining code:** `write_behind.rs` `next_wal_sequence` (atomic `fetch_add`) + `assign_wal_sequence`;
  the seed, `wal/mod.rs::max_observed_sequence` (folds the `max_version` that
  `engine_store.rs::applied_watermarks` returned at `open_over_store`).
- **Enforcing test:** `write_behind.rs::tests::wal_sequence_assignment_is_strictly_monotone_per_partition`
  — 8 tasks on 8 DISTINCT partitions × 250 assigns each, asserting BOTH clauses: each partition's own
  returns are strictly increasing in ARRIVAL order (per-partition monotonicity, the `M > N` step), and
  all 2000 values are globally distinct (no reuse). Spreading across partitions is load-bearing for
  discrimination, not incidental: `assign_wal_sequence` mints inside `with_partition`, i.e. under that
  partition's OWN mutex, so a single-partition variant stays GREEN — and the whole lib suite with it —
  when the `fetch_add` is replaced by a racy load/yield/store, because the lock serializes the bump and
  hides whether the counter is atomic at all. Across 8 partitions the mutexes no longer overlap and the
  same mutation goes RED on the ARRIVAL-ORDER assertion (observed: partition 0 returned `… 83, 75 …`,
  i.e. the counter moved backwards), which aborts the test before the distinctness assertion is reached;
  a distinctness-only variant of this test reports the same break as ~705 distinct values out of 2000.
  Mutation-verified in both directions (green with `fetch_add`, red without). The seed:
  `store_mode_tests.rs::a11_the_sequence_seed_is_above_the_engine_watermark_of_a_fully_collected_partition`
  (watermarks); the seed above stored record versions,
  `store_mode_tests.rs::v10_a_write_after_a_restart_takes_a_sequence_above_every_stored_version`
  (`TG-WAL-015`).
- **Violation consequence:** sequence reuse or non-monotone assignment breaks the prefix-complete
  watermark; a write sequenced at or below a stored record version is discarded by its own replay
  after a crash (`TG-WAL-015`) — an acked write lost.
- **Discovered by:** SPEC-354 Review v2 (cataloguing the gate-free warrant's premises).
- **Status:** decided, **enforced**.

### TG-WAL-011: WAL recovery replays the unapplied window in strictly ascending sequence order

- **Scope:** `Wal::unapplied` ordering contract + `WalRecovery::run` replay loop.
- **Statement:** `Wal::unapplied` returns the unapplied window sorted strictly ascending by WAL
  sequence — a defensive `sort_by_key(|e| e.sequence)` that holds REGARDLESS of the order frames were
  appended or enumerated across segments — and `run` replays that Vec in order. A frame at sequence
  `M > N` is therefore always replayed AFTER the frame at `N` (the order `TG-WAL-015`'s per-key hold relies on), and the
  contiguous-success frontier the applied watermark advances to is well-defined by sequence. In
  store mode the window is replayed in batches that keep this order — a batch takes the next frames
  in sequence and applies its writes in that order — and the partition's row is committed
  in the batch of the frames it covers, so it is never durable without them. A stream segment
  holds the frames of every partition, each frame carrying its partition and sequence; the window
  of a partition is gathered from every segment of either layout and sorted the same way, so the
  order in which the writer interleaved partitions in the stream does not reach replay.
- **Maintaining code:** `wal/mod.rs::WalWriter::unapplied` (the `all.sort_by_key(|e| e.sequence)`
  before the `applied_seq` filter) + `WalRecovery::run`'s in-order replay loop; in store mode
  `WalRecovery::replay_partition` and `commit_batch`.
- **Enforcing test:** `wal/mod.rs::tests::wal_recovery_replays_in_strictly_ascending_sequence_order`
  — frames appended out of order (seq 3, 1, 2) are returned by `unapplied` and replayed 1, 2, 3.
  Mutation-verified: removing the `sort_by_key` fails the FIRST assertion (`unapplied`'s returned order,
  `left: [3, 1, 2]` vs `right: [1, 2, 3]`), which aborts the test before the replay-order assertion is
  reached — so the enforcement is real, but it is the enumeration-order assertion that discriminates.
  Store mode: `batched_replay_tests.rs::c01_a_replay_batch_is_one_durable_engine_write_with_its_row`
  (redb: no `unsynced_write_survives_process_crash`; the row is in the one durable write of its
  batch), `c04_replay_batches_respect_1000_frames_or_8_mib`,
  `c06_a_kill_between_replay_batches_resumes_from_the_last_committed_row`. The stream:
  `wal/mod.rs::r_b_recovery_replays_each_partition_in_sequence_order` (one partition's frames out
  of sequence order in a stream segment replay strictly ascending, and a frame at or below the
  watermark is skipped), `r_b_unapplied_reads_only_the_partitions_frames`,
  `r_b_recovery_reads_v2_and_v3_together`.
- **Violation consequence:** out-of-order replay would let a stale Remove delete a strictly-newer
  re-creation replayed before it, or miscompute the contiguous frontier — an acked-write loss.
- **Discovered by:** SPEC-354 Review v2 (cataloguing the gate-free warrant's premises).
- **Status:** decided, **enforced**.

### TG-WAL-012: A `WalOp::Store` OR frame is a COMPLETE post-state snapshot of one key

- **Scope:** `WalOp::Store` frames carrying `WalStorePayload::Record(RecordValue::OrMap { .. })`
  — produced today by push-diff, by an OR op that changed nothing under armed delta framing, by
  every OR write under the kill-switch (`TOPGUN_OR_DELTA_WAL=false`), and by a plain `put` of an OR
  value (`MapDataStore::add` takes the same arm; no property drives it); also held, decode-only,
  by WALs that older binaries wrote — as read by `WalRecovery::prepare_entry`'s absolute-set write.
- **Statement:** such a frame carries the key's WHOLE post-state as of its own sequence: the live
  record set AND the tombstone set. Every effect at or below that sequence, removes included, is
  therefore already inside it. No partial, live-set-only or field-projected OR snapshot is framed.
- **Maintaining code:** the single snapshot emission site, `WriteBehindDataStore::add_marked`'s
  fallback arm. It frames `src.to_value()`, a clone of the slot the write itself stores: for an
  in-place write the engine's cell (`update_in_place`'s write-through), for a plain put the value
  the engine just made resident (for `MapDataStore::add`, the value its caller passed). The
  payload type guarantees only that `records` and `tombstones` are present, not that they are
  complete.
- **Enforcing test:** `or_snapshot_frame_proptest::tg_wal_012_push_diff_snapshot_frames_the_whole_slot`
  and its three siblings, one property per producer path (below). Each compares the frame a
  capturing WAL receives with the key's resident slot read inside that `append`, as multisets of
  records and tombstones, over random live and tombstone sets, and each is reddened by a mutant that
  strips its path's framed tombstones or records at the emission site.
  `wal_harness::cases::tg_or_003_ac3c_snapshot_frame_is_an_absolute_set_not_a_union` enforces the
  CONSEQUENCE — a snapshot tombstoning a live durable tag must REPLACE the slot, not union with it.
  `a_no_effect_or_write_frames_a_full_record_that_cannot_resurrect_it` is supporting evidence for
  two fixed no-effect writes. The four properties:
  - `tg_wal_012_push_diff_snapshot_frames_the_whole_slot` — push-diff (SYNC OR ingest);
  - `tg_wal_012_no_witness_or_op_snapshot_frames_the_whole_slot` — an OR op that changed nothing
    under armed delta framing (re-delivery, remove-wins-suppressed add, duplicate remove);
  - `tg_wal_012_kill_switch_off_snapshot_frames_the_whole_slot` — every OR op and the tombstone
    prune under the kill-switch;
  - `tg_wal_012_value_put_snapshot_frames_the_whole_slot` — a plain `put` of an OR value.
- **Producer scope:** frames written by older binaries (legacy WALs) are not produced by this tree
  and cannot be covered by a producer property; their completeness rests on those binaries. Delta
  frames (`TG-OR-003`) and `Remove` frames are not snapshots.
- **Violation consequence:** the absolute-set write in `prepare_entry` becomes UNSAFE. Completeness,
  not recency, is what licenses that replace: tombstones a partial snapshot omitted would come back
  from the store's older value, resurrecting deleted tags after a crash. It is the load-bearing
  precondition of the OR fold's warrant (`TG-OR-003`).
- **Scope note (`TG-WAL-015`):** the absolute-set write runs only for a snapshot frame above its
  key's stored record version; one at or below it is discarded before the replace. Completeness is
  still what licenses the replace of every snapshot the gate admits.
- **Discovered by:** SPEC-349b Review v1 — the one precondition of that warrant left uncatalogued.
- **Status:** decided, **enforced**.

### TG-WAL-013: The data directory is never older than the WAL directory it is opened with

- **Scope:** `WalWriter::open_over_store` (store mode, the server's WAL) over the
  `EngineMapDataStore` of the data directory; `wal-collected` in the WAL directory; recovery and
  the sequence seed in store mode.
- **Statement:** every partition's applied watermark — the engine row, or the `.applied` sidecar
  it is about to be imported from — is at least the `wal-collected` mark of the WAL directory, or
  the start is refused with nothing written (`WAL directory check: refusing to start: the data
  directory is older than the WAL directory …`, the first partition below its mark named).
  `wal-collected` is durable before any segment it covers is unlinked, and never exceeds the
  durable watermark. Over the node-wide stream: when a stream segment is collected, the
  `wal-collected` value of every partition `p` with a frame in it becomes
  `G(p) = max(G(p), the highest sequence of p in that segment)`, and partitions without a frame
  there keep theirs; the segment is collected only when that highest sequence is at or below the
  bound of `p` (the lower of the WAL's durable copy and the store's synced row, `TG-WAL-003`), so
  `G(p) ≤ W(p)` always holds, and `wal-collected` is written and fsynced before the unlink. The
  engine migration (`TG-ENG-008`) copies the watermark rows byte for byte, so a migrated data
  directory carries the watermarks the WAL directory beside it was collected against. A data directory with no applied watermarks (no `wal_watermark` marker)
  beside a WAL directory that holds `wal-collected` is refused unless the store is
  `wal_import_pending` (just migrated from the old file) — so neither a pre-marker data
  directory beside a WAL directory after `kill -9` (no hints) nor one beside a WAL directory
  after a stop with hints is imported silently.
  - *The reverse case — a WAL directory older than the data directory.* It is not refused, and
    it replays nothing wrong and reuses no sequence; no shared id or epoch ties the two
    directories. (i) The replay window is above the engine watermark: `unapplied(p)` hands only
    frames with `sequence > W(p)`, so every frame of the older copy at or below `W(p)` is
    filtered, and a frame at or below `W(p)` that reached recovery would refuse the start
    (`WAL recovery: refusing to start: partition {p} holds frame {sequence} at or below its
    applied watermark {W}; …`), never be re-applied. (ii) The sequence counter is seeded from
    the engine, `max(W(p), max_version, the highest sequence in any segment)`, `max_version`
    being at least every stored record version (`TG-WAL-015`), so a new write never takes a
    number at or below a stored watermark or record version. Hence nothing acknowledged **and already in the data
    directory** is lost or overwritten. What the data directory does not hold is only what the
    WAL held above `W(p)` at the moment the data directory was copied; after a stop that exited
    0 **and logged `write-behind shutdown: rollback hints written` with `drained=true`** that set
    is empty — except a frame recovery left unapplied because the store refused it at the start
    (TODO-823): it stays above `W(p)`, and its segment stays in the WAL directory after such a
    stop — so a backup of both directories taken after such a stop loses nothing acknowledged
    whichever of the two copies is older. An exit 0 alone is not enough: a drain that timed out
    exits 0 with frames above `W(p)` (`drained=false`). A copy of a running server is not a
    backup.
- **Maintaining code:** `wal/mod.rs` — `open_over_store` (the import decision, the
  `wal-collected` read, `refuse_collected_above_watermark`), `write_wal_collected`, the
  collection tick (the mark written before the unlink, `G(p) ≤` the durable watermark),
  `unapplied`, `max_observed_sequence`, `covered_stream_segments`; `WalRecovery::run` (the
  refusal of a frame at or below the engine watermark); `engine_store.rs` `applied_watermarks`
  (the watermarks and `max_version`).
- **Enforcing test:** `store_mode_tests.rs::a09_a_data_directory_older_than_the_wal_directory_is_refused_and_nothing_is_written`
  (both variants: a data directory below the collected mark, and one with no applied watermarks
  beside the WAL directory of a killed run and of a clean stop),
  `a08_the_collected_mark_is_durable_before_the_first_unlink`,
  `wal/mod.rs::r_b_collection_unlinks_only_fully_covered_stream_segments` (the `G(p)` rule: a
  stream segment is unlinked only once every partition in it is covered by the store's watermark,
  and `wal-collected` is raised to its highest sequence of each),
  `rocks_store.rs::r_c_migrated_store_with_watermark_opens_and_reopens`,
  `a24_a_store_just_migrated_beside_a_used_wal_directory_imports_the_sidecars_once`; the reverse
  case `a19_a_wal_directory_older_than_the_data_directory_replays_nothing_at_or_below_the_watermark_and_reuses_no_sequence`;
  the migrated case end to end, `tests/integration-rust/map-name-rollback.test.ts` R-D.
- **Violation consequence:** a data directory restored from an older backup beside a newer WAL
  directory would serve without the frames the WAL has already collected — acknowledged writes
  silently gone — or a sidecar no longer describing the data directory would be imported as its
  watermark.
- **Not claimed:** that a data directory and a WAL directory from two different nodes, or from
  two unrelated runs, are recognised as such; only the order of the two copies is checked.
- **Discovered by:** SPEC-395a.
- **Status:** decided, **enforced**.

### TG-WAL-014: Group commit — a `per_op` append resolves only after an fsync that covers it; one fsync serves a whole group; no fsync on the writer or under an append's lock; no frame acknowledged before its segment is durably open

- **Scope:** the WAL the server opens: one node-wide log stream (`wal/log_writer.rs`) — one
  log-writer thread that owns the active stream segment and writes the frames of every partition
  into it, fed by a bounded channel (8192 submissions; a producer that finds it full waits), and
  one syncer thread that fsyncs what the writer wrote.
- **Statement:**
  1. Under `per_op` an append resolves only once the syncer has published a durable position at
     or past its frame, from an fsync that began after the frame was written (acked ⇒ durable,
     `TG-WAL-001`).
  2. Every frame written before an fsync begins shares it: at most one fsync per group, however
     many of the 271 partitions the group spans; the group grows with load.
  3. No fsync runs on the writer thread or under any lock an append takes — rotation included:
     the writer rotates into a new segment and keeps writing while the old segment's tail and the
     new header are fsynced by the syncer.
  4. No frame of a segment is acknowledged, under `per_op` or `batched`, before its header, its
     directory entry and the tail of every earlier segment are durable (none of it under `none`,
     which never fsyncs); a rotated segment counts as sealed, and may be collected, only once the
     syncer has fsynced it to its end.
  5. A failed write or fsync, a panic of the writer, and a writer without progress for 30 s while
     a submission waits are fail-stops (`TG-WAL-007`, exit 134).
- **Maintaining code:** `wal/log_writer.rs` — the writer loop (one vectored write per group),
  `rotate`, the syncer (start rule, publication of the fsynced position, the open of a new
  segment), the progress watchdog; `wal/mod.rs` `append`.
- **Enforcing test:** `log_writer.rs::r_e_per_op_resolves_only_after_covering_fsync` (clauses 1
  and 2: 64 `per_op` appends over 64 partitions, the fsync parked — none resolves; released —
  all resolve, made durable by at most two fsyncs), `r_e_writer_writes_while_fsync_runs` (clause
  3: with an fsync parked, `batched` appends still resolve), `r_e_rotation_never_waits_on_fsync`
  (clauses 3 and 4: with the old tail's fsync parked the writer rotates and keeps writing, and no
  frame of the new segment resolves before the old tail and the new header are fsynced, the
  segment renamed and the directory fsynced), `r_e_rotation_old_tail_fsync_resolves_per_op`,
  `r_e_rotation_seals_only_after_sync`, `r_e_rotation_under_none_runs_no_fsync`,
  `r_e_rotation_crash_image_recovers_the_old_segment_newest`,
  `r_e_batched_fsync_rate_is_independent_of_partitions` (clause 2 under `batched`: 10 000 appends
  over 271 partitions, at most one fsync per 10 ms window plus one per 100 frames, plus one),
  `r_e_batched_fsync_error_fail_stops`, `r_e_no_progress_fail_stops`,
  `r_e_a_panicked_writer_fail_stops` (clause 5), `r_e_a_cancelled_send_leaves_no_depth`.
- **Violation consequence:** a `per_op` write acknowledged before it is durable (an acked write
  lost on a power loss); one fsync per partition per window again — up to 271 device barriers on
  macOS; appends stalled behind an fsync; a frame acknowledged in a segment whose header a crash
  can lose, so recovery cannot read it.
- **Not claimed:** an fsync that never returns (a hung device): it stalls the syncer, so no
  `per_op` append and no frame of a segment not yet published open resolves, and nothing detects
  it — the no-progress bound watches the writer, which keeps writing until the channel is full.
  `per_op` throughput on the server path: each partition worker waits for its own append, so it
  stays below the number of workers divided by the fsync latency (TODO-931). Absolute figures
  on Linux (TODO-939).
- **Discovered by:** SPEC-409e (the per-partition fsync under the append lock, one fsync per
  partition per window).
- **Status:** decided, **enforced**.

### TG-WAL-015: WAL replay above the applied watermark is an idempotent merge: a frame at or below its key's stored record version changes nothing

- **Scope:** store-mode WAL recovery (`WalRecovery::prepare_entry`, `prepare_frame`, `reprepare`,
  `replay_partition`, `commit_batch`, `ReplayProgress`) over `EngineMapDataStore` and every test store
  that keeps watermarks (`WatermarkKeeping`); the write-behind flush that commits buffered writes;
  the WAL sequence seed; the collection tick. Every frame kind: LWW and legacy `Store`, OR snapshot
  `Store`, `Remove`, `OrDelta` Add, Remove and Prune. Primary records only (`0x10`); backup rows
  (`0x11`) have no version.
- **Statement:** for a primary record of key `K` the store keeps a **record version** — the WAL
  sequence of the newest write whose effect the stored state reflects, and whether that write
  removed `K` — in a `0x12` row committed in the same engine batch as the record state it
  describes. Replay discards every frame of `K` at or below that version without writing anything,
  and applies a frame above it as before. So, above the horizon, replaying a frame again, or
  replaying a stale frame of `K` alone, changes no record and no version row, and a key's version
  never advances past a frame of it that replay left unapplied unless a written frame that
  subsumes the key covers it. **Exception, a map without an id:** a Remove committed (flushed or
  replayed) while its map has no registry id stores no row, because the store holds no record of
  the map. Its key then has no version, so its frames above `W(p)`, that Remove included, replay
  forward in sequence order and leave the key absent; an older frame of it replayed alone would
  apply. Once the map has an id, replaying that Remove, if it is still above `W(p)` and the newest
  frame of its key, stores the row, and replays after that change nothing. **Horizon:** the claim holds above each WAL partition's applied
  watermark `W(p)`, the local replay horizon. No frame at or below `W(p)` is replayed (recovery
  refuses one, `TG-WAL-013`), and version rows at or below the durable `W(p)` are dropped, so a key
  with no row has version 0 and replays forward. The `max_version` row is at least every stored
  version row and is never dropped, and the WAL sequence counter is seeded above it, so a write
  made after a restart never takes a sequence at or below a stored version (`TG-WAL-010`).
- **Warrant:**
  - **A version is written with its record.** A `commit` writes, for a `Put { seq }` or
    `Remove { seq }` above its partition's watermark after the commit (`W'(p)`), the record change
    and the version row `(seq, kind)` in one engine batch (`TG-ENG-001`). A write at or below
    `W'(p)` writes no version row: no frame there is replayed, so no decision reads one. A version
    row below the row the key holds refuses the whole commit with nothing written
    (`record version regression refused: {map}/{key} holds {held}, the commit carries {seq}`);
    equal is a re-commit. `seq = 0` (a store with no WAL) writes neither a version row nor
    `max_version`; a Remove of a map with no registry id writes no version row and issues no id
    (`TG-TEN-002`, `TG-ENG-005`). That is safe: no id means that no Put of any key of the map has
    committed, or that a drop of the map made every frame of it durable first, so the store holds
    nothing of the key and an older frame of it above `W(p)` is never replayed without that
    Remove's frame after it. Every commit that stores a record at a non-zero sequence raises
    `max_version` to its highest such sequence, in the same batch, under the commit lock, and the
    in-memory copy is raised only after the engine write returned `Ok`. A flushed entry stores as
    its version the highest WAL sequence it resolves — its own frame's; the sequences carried onto
    it are older writes of the same key, whose effects its value carries (`TG-WB-009`).
  - **The gate.** `prepare_entry` first reads the key's version from the store; a frame whose
    sequence is at or below it is discarded, counted as replayed for the frontier. A read error is
    a prepare failure of that frame. Within a replay batch a key's frames are ascending
    (`TG-WAL-011`), so a later admitted frame is always above an earlier one; the overlay keeps
    values only.
  - **The seed.** `max_observed_sequence` is the highest of the applied watermarks, the
    `max_version` read at the store open, and every retained frame — so the seed is above every
    version even when the WAL ends below one (a `batched` power loss, a WAL cut to its last fsync,
    a WAL directory older than the data directory).
  - **Per-key prefix completeness.** A frame of `K` that fails in prepare or that the store refuses
    is an unresolved frame of `K` until it is written later in the same run (prepared again after
    a refusal in its batch); the highest of them is `F(K)`. A frame that subsumes the key
    (`Store`, `Remove`) prepares normally: its state is complete, so its version covers the failed
    frames below it. A non-subsuming frame of `K` with an unresolved frame of `K` below it folds
    onto the overlay only when its part has already written a subsuming frame of `K` above the
    highest unresolved frame of `K` below it; otherwise it is left unapplied and is unresolved
    itself. A committed frame releases `K` only when it subsumes the key, was written (not
    discarded by the gate) and lies above `F(K)` read when its commit returned. The decision is
    made in `prepare_frame`, the one path of the first preparation and of `reprepare`, so a part
    prepared again after a refusal decides against the refused frames. A frame the store refuses
    as its own inconsistency (`StoreBroken(Inconsistent)`, `TG-WB-010`) is such a refused frame:
    it is refused alone and held, its line carries `cause="inconsistent"` (`prepare` for a frame
    that failed or was held in prepare, `refused` for any other refusal), and the replay of its
    partition goes on; only the other `StoreBroken` causes end it.
  - **Reclamation.** The collection tick, after the store made the watermarks durable, drops the
    version rows at or below their partition's durable watermark: candidates are read from a
    snapshot, then each is read again under the commit lock and deleted only while still at or
    below the watermark, at most 1 000 deletes per lock hold. A durable watermark never reverts, so
    a dropped row could only have gated a frame that is never replayed again. `max_version` is
    never dropped. A failed reclaim logs at `WARN`, and the tick still collects segments; a tick
    that could not read the watermarks drops nothing. A reclaim during recovery is safe: the
    durable watermark is never above recovery's committed contiguous frontier, and every frame
    still to prepare lies above it.
- **Maintaining code:** `storage/datastores/engine_store.rs` — `version_row_key`,
  `decode_version_value`, `RecordOp::Version`, `push_versions`, `write_ops`, the `max_version`
  row held with the watermarks under `applied`, `load_version`, `reclaim_record_versions`,
  `read_store_metadata` (`0x12` admitted), `drop_map` (`TG-TEN-002`);
  `storage/wal/mod.rs` — `prepare_entry` (the gate), `prepare_frame` / `held_below`, `HeldKeys`,
  `ReplayOverlay` (`subsuming`), `ReplayProgress::release`, `log_unreplayed`, `commit_batch`,
  `max_observed_sequence`, the collection tick's reclaim; `storage/datastores/write_behind.rs` — the
  flush's version (the highest WAL sequence an entry resolves, `0` with no WAL);
  `storage/map_data_store.rs` — `StoreWrite::{Put, Remove}` `seq`, `KeyVersion`, `load_version`,
  `reclaim_record_versions`, `AppliedWatermarks::max_version`, `WatermarkKeeping`.
- **Enforcing test:** the engine rows — v01 and v03–v13 in
  `engine_store_tests.rs::record_versions::{mem,rocksdb}`, over the in-memory and RocksDB engines;
  v02 in `engine_store_tests.rs::record_versions`, over the in-memory engine (crash image) —
  `v01_a_commit_stores_version_rows_in_the_r1_layout`,
  `v02_a_crash_shows_the_record_and_its_version_together_or_neither`,
  `v03_a_write_at_or_below_the_watermark_stores_no_row`, `v04_a_malformed_version_row_is_an_error`,
  `v05_a_remove_of_a_map_without_an_id_writes_nothing`,
  `v06_a_commit_at_sequence_zero_writes_no_version`,
  `v07_a_failed_engine_write_does_not_raise_max_version`,
  `v08_a_version_regression_is_refused_and_writes_nothing`,
  `v09_max_version_is_lazy_and_a_malformed_one_refuses_the_open`,
  `v10_a_tenant_drop_removes_the_version_rows_of_its_maps`,
  `v11_version_rows_open_and_0x14_is_still_refused`,
  `v12_reclaim_drops_rows_at_or_below_the_watermark_only`,
  `v13_a_malformed_version_key_does_not_stop_the_reclaim`, and
  `engine_store.rs::sealing_tests::seal_and_unseal_passes_leave_record_versions_byte_identical`;
  the gate per frame kind, `wal/mod.rs::tests::replay_version_gate_discards_a_frame_at_or_below_the_version_isolated`,
  `replay_version_gate_covers_or_crosskind_and_legacy_frames`,
  `replay_remove_deletes_above_the_version_and_is_discarded_at_or_below_it`; idempotence, the
  `replay_idempotence_tests` module (every frame kind replayed again and alone after a full
  replay, each stale case named, `equal_version_add_does_not_reorder`,
  `a_remove_replayed_before_its_map_has_an_id_gains_its_version_at_the_next_replay`, and the
  property over random op sequences, flush points, watermark pins and crash points); the harness defect modes
  `wal_harness::cases::ac4_5_replay_clobber_caught_by_value_equality_oracle` and
  `ac1_ac6_stale_remove_clobber_caught_by_o1_oracle` (gate off, caught by their oracles), and
  `ac12_out_of_stamp_order_writes_recover_to_the_last_arrival`; the seed,
  `wal/store_mode_tests.rs::v10_a_write_after_a_restart_takes_a_sequence_above_every_stored_version`;
  per-key prefix completeness, `store_mode_tests.rs` —
  `v11_a_refused_or_add_holds_the_later_or_remove_of_its_key_and_both_apply_at_the_next_boot`,
  `v11_a_store_after_a_refused_frame_commits_and_its_version_covers_that_frame`,
  `v11a_an_or_delta_after_a_written_store_of_its_held_key_applies_at_the_same_boot_as_on_main`,
  `v11b_a_later_delta_failing_on_its_own_keeps_the_key_held_past_the_written_store`,
  `v11c_a_refused_store_of_a_held_key_holds_the_delta_prepared_after_it`,
  `v11d_a_store_the_gate_discards_releases_nothing_and_the_next_delta_stays_held`,
  `v11e_a_store_refused_after_a_delta_does_not_hold_that_delta_on_the_second_preparation` (the
  hold is decided by the unresolved frames of the key below the frame),
  `v11f_a_frame_written_on_the_second_preparation_holds_its_key_no_longer`,
  `v12_a_frame_failed_in_prepare_holds_the_later_delta_of_its_key`,
  `recovery_holds_an_inconsistent_frame_and_replays_the_rest_of_its_partition` and
  `v13_a_frame_failed_at_boot_is_discarded_once_a_live_write_of_its_key_is_flushed_above_it`;
  the flush order, `write_behind_batch_tests.rs::b20_a_key_commits_in_wal_order_across_passes_and_a_coalesced_survivor_stores_its_own_wal_sequence`;
  reclamation, `wal/durable_collect_tests.rs` —
  `ac14_rows_above_the_durable_watermark_stay_and_the_tick_after_it_passes_them_drops_them`,
  `ac14_a_commit_rewriting_a_row_above_the_watermark_between_the_snapshot_and_the_lock_keeps_it`,
  `ac14_no_lock_hold_deletes_more_than_1000_rows`, `ac14_a_tick_whose_watermark_read_fails_drops_nothing`,
  `ac14_a_failed_reclaim_warns_and_the_tick_still_unlinks_what_the_watermarks_cover` and
  `ac14_a_reclaim_between_two_replay_batches_leaves_the_recovery_result_identical`; real crashes,
  `wal/batched_replay_tests.rs::c90_crash_loop` (SIGKILL loop under `per_op` and `batched`: every
  frame left above the watermark replays again with no row changed, `max_version` never decreases,
  no sequence at or below it is handed out);
  the over-the-wire rollback refusal, `tests/integration-rust/version-rollback.test.ts`.
- **Violation consequence:** after a crash, a stale or repeated frame overwrites newer stored
  state — an acknowledged write lost, a removed value back, an OR tag reordered or revived; a
  write made after a restart sequenced at or below a stored version and discarded by its own
  replay; a key's version advanced past a frame left unapplied, which is then lost.
- **Not claimed:**
  - Idempotence below the applied watermark: a frame there is refused, not replayed, and its
    version row is dropped. A tier that replays from below the watermark (a snapshot, a cold tier)
    must lower the horizon, fence collection at capture and filter tenant-dropped maps (TODO-844).
  - A frame recovery leaves failed (TODO-823) is not applied again once a live write of its key
    flushes a higher version: the node served the key without it, and the live write was made over
    that state. The **held frames** — the non-subsuming frames of a key that follow an unresolved
    frame of that key with no written subsuming frame of it above the highest unresolved frame of
    the key below them — share that
    outcome: left unapplied at that boot with their failed predecessor, served without, and lost
    for good once a live write of the key flushes above them. This is TODO-823's class (a key whose
    earlier frame failed at boot). A frame that follows a written subsuming frame of its key above
    every unresolved frame of the key below it is not held: it is applied at that boot.
  - A store that refuses writes stalls the watermark of every partition with a pending write, and
    a pending frame holds the later non-subsuming frames of its key, so every key of those
    partitions written meanwhile keeps a version row until the store accepts again — for as long
    as the refusal lasts (`TG-WB-009`).
  - The first boot of this binary after an unclean `batched` stop of an older binary: no version
    row exists yet, so a retained older frame of a key can overwrite a newer value whose frame was
    never fsynced — within the `batched` loss contract. A stop of the older binary that logs
    `drained=true` before the upgrade leaves no frame above the watermark.
  - Anything about the stamp of a remove. A Remove frame may carry one (`WalEntry.timestamp`), and
    its replay stores it with the delete, in the `0x13` row of the key (`TG-ENG-004`), but the gate
    never reads it: a stamped Remove is discarded at or below its key's version like any other
    frame (`stale_stamped_remove_over_a_newer_value_is_discarded`). A removed key's version row
    lives only until the watermark passes it; its `0x13` row lives by its own rules.
  - Versions across nodes: a version is comparable only within one node's WAL sequence space;
    moving or adopting a partition must ship its rows and seed above them (TODO-850). Cross-node
    LWW by HLC (TODO-1002).
  - The backup keyspace (`add_backup` / `remove_backup`), and writes made outside `commit`, which
    write no version.
  - Version rows are not sealed under encryption at rest (`TG-ENC-002` covers values): they hold
    record keys and sequences.
- **Supersedes:** `TG-WAL-006` (the LWW HLC replay gate, deleted) and `TG-WAL-009` (unconditional
  Remove replay).
- **Discovered by:** SPEC-419 (TODO-849).
- **Status:** decided, **enforced**.

### TG-WAL-016: A client op's WAL frame carries its replay mark, and recovery rebuilds the mark of every frame it stores

- **Scope:** the frame of a client op's write (`WalEntry::op_mark`, encoded as the payload key
  `opMark`), the writer token that carries the mark to it (`KeyWriteToken::op_mark`, forwarded by
  `DefaultRecordStore` through `MapDataStore::add_marked` / `remove_marked` to
  `WriteBehindDataStore`), the coalesce of buffered entries (`DelayedEntry::holds_mark`), WAL
  recovery (`ReplayProgress::settle`, `WalRecovery::run`), the hand-off
  (`Wal::take_recovered_op_marks`, `MapDataStore::take_recovered_op_marks`) and the seed in
  `CrdtService::new`.
- **Statement:**
  (a) *Which frames.* A frame carries the mark `(tenant, principal id, kind, origin, id)` of the op
  whose apply wrote it iff that op had an identity and a scope and its replay check answered
  *apply* (`TG-SYNC-005` (a), (b), (d)). Every other frame — the expiry sweep, the prune pass, push
  diffs, cross-node merges, backups, `remove_all`, anonymous or `TOPGUN_NO_AUTH` callers, ops
  without `opOrigin` or a decimal id — carries none and is byte for byte what a binary without the
  field writes. The mark rides the writer token of the op's own key, so it never reaches a frame of
  another key (`TG-KEY-002`).
  (b) *Encoding.* `opMark` is a msgpack array of exactly five elements
  `[tenant: str | nil, principal_id: str, kind: 0 (user) | 1 (guest), origin: 32 lowercase hex,
  id: uint ≤ 2⁵³ − 1]`, omitted when there is no mark. The segment header, `payload_schema` (1),
  frame version, CRC and length rules are unchanged, and no store row is added; a sealed segment
  seals the mark with its frame (`TG-ENC-003`).
  (c) *Lenient decoding.* Any well-formed msgpack value under `opMark` is consumed whole, and one
  that is not exactly the shape of (b) decodes as no mark; the rest of the frame decodes as without
  it. A frame never becomes corrupt or a dropped tail because of its mark, and a reader without the
  field skips the key.
  (d) *Coalescing.* An entry that carries the sequence of a marked frame (`holds_mark`) and is
  retired by a subsuming survivor hands it the lowest of its sequences, which stays pending until
  the survivor is stored; the others resolve early. So, the applied watermark being a prefix
  (`TG-WAL-005`), a marked frame stays above the watermark until the entry that carries its effect
  is stored. A non-subsuming survivor and `retire_into_queued` carry every sequence, and the flag,
  as before.
  (e) *Rebuild.* Recovery reads only frames above the applied watermark (`TG-WAL-015`). A frame
  contributes its mark iff it settles as stored: written by a replay commit that returned `Ok`, or
  discarded by the record-version gate because its key's stored version covers it. A frame that
  fails to prepare, is held by an earlier failed frame of its key, or is refused contributes
  nothing; when a partition's replay stops at a broken store, the parts committed before the stop
  contribute and the rest does not. At most 3870 marks (⌈2²⁰ / 271⌉) per WAL partition are kept,
  those of the highest sequences; the others are dropped and counted.
  (f) *Seed.* The marks pass from recovery through the WAL writer to the write-behind store, which
  hands them out once; `CrdtService::new` keys each through `AppliedOps::replay_key` on the op it
  names and marks it, so it lives in the partition of its key, never of its frame, and counts
  against the index's bounds like any mark. Marking is idempotent, so two frames of one op give one
  mark.
- **Warrant:** a mark exists after a restart only through its frame, and only when the frame's
  effect is in the store, so a re-send skipped by a rebuilt mark is an op whose effect the node
  holds; a lost frame loses the mark with the effect, and the re-send is applied once.
- **Visible to an operator:** the `WAL recovery complete` line carries `op_marks` (kept) and
  `op_marks_dropped` (dropped by the cap). No log line and no debug print of a frame names a
  principal id or an origin (`OpMark` prints `OpMark(..)`).
- **Enforcing test:** `a_resend_after_a_crash_of_an_op_whose_frame_was_above_the_watermark_is_not_applied_again`,
  `a_coalesced_earlier_op_survives_a_crash`,
  `a_resend_of_an_op_whose_frame_the_gate_discards_is_not_applied_again`,
  `a_resend_of_an_op_whose_frame_recovery_could_not_apply_is_applied`,
  `the_service_seeds_the_recovered_marks_into_the_keys_partition` (`service/domain/crdt.rs`);
  `recovery_marks_the_frames_that_settled_as_stored_and_only_them`,
  `recovery_stopped_by_a_broken_store_marks_the_parts_committed_before_it`,
  `recovery_keeps_the_newest_marks_up_to_the_cap_and_counts_the_rest`,
  `recovery_reads_no_frame_at_or_below_the_watermark_for_marks`,
  `an_op_mark_of_another_shape_decodes_as_no_mark_and_the_frame_as_without_it`,
  `an_unmarked_frame_encodes_to_the_bytes_of_a_frame_without_the_field` (`storage/wal/mod.rs`);
  `a_marked_write_frames_its_mark_and_no_other_write_frames_one`,
  `a_marked_frame_stays_pending_until_its_subsuming_survivor_is_stored`,
  `a_retry_entry_retired_into_the_queue_hands_its_mark_on`,
  `a_subsuming_coalesce_keeps_the_lowest_of_the_carried_sequences`
  (`storage/datastores/write_behind.rs`);
  `every_write_forwards_the_mark_of_its_writer_token` (`storage/impls/default_record_store.rs`).
- **Not claimed:**
  - A mark for an op whose frame was at or below its partition's applied watermark at the restart
    — every op flushed before the stop, so every op after a clean (drained) stop. Frames still in
    the WAL directory below the watermark are not read. Durable evidence below the watermark is
    TODO-1069's next step.
  - An op whose apply wrote no frame (an OR in-place write that changed nothing), and maps with no
    WAL (`STORAGE_BACKEND=null`, ephemeral maps).
  - An acked op whose frame the `batched` window lost (`TG-WAL-002`): the mark is lost with it and
    the re-send is applied once.
  - An op applied twice before the crash (its apply cut after the frame, then re-sent live) stays
    applied twice; its two frames give one mark.
  - Marks beyond the caps: the recovery cap of (e) and the index's bounds at the seed
    (`TG-SYNC-005` (g)); those re-sends are applied.
  - A cluster: frames and marks are node-local.
  - A rollback to an older binary: it ignores the marks, and the frames it writes carry none.
  - Privacy at rest: with encryption at rest off, WAL segments hold the tenant, principal id,
    origin and op id of every marked client write until the segment is collected.
- **Discovered by:** SPEC-446b (TODO-1069).
- **Status:** decided, **enforced**.

### TG-WB-001: The flushed watermark is prefix-complete — no mid-range hole

- **Scope:** entry-ordering-space pending set / `flushed_watermark()` (tombstone fence
  consumer; INDEPENDENT of TG-WAL-005's wal_seq-space tracker).
- **Statement:** `flushed_watermark()` never returns a value above a still-buffered sequence;
  assign+track is atomic under one lock (the mid-range-hole guard); and over an inner store that
  keeps commit counters (`commit_durability` is `Some`) the value `flushed_watermark()` returns
  only increases and is covered by a completed durable point of the inner store: it is published
  only once the inner store's `durable` count reaches the count of returned commits read after
  the value was captured (`commit_durability`, read without the commit lock) — at once when an
  earlier durable point already covers that count, else after the sync that does; over any other inner store it is the
  prefix-complete value itself. With unsynced pass commits pruning may lag by up to two
  collection ticks plus one frontier refresh.
- **Maintaining code:** `seq_fence.rs` `SequenceFence::{assign, resolve, watermark}`;
  `engine_store.rs` `commit_durability` and the counters `commit` and
  `durable_applied_watermarks` raise.
- **Enforcing test:** `write_behind.rs::ac3c_flushed_watermark_prefix_complete_never_exposes_hole`
  + surrounding block (coalesce-resolves-a-hole, prune-frontier-stall regression), and
  `write_behind_batch_tests.rs::b10_a_refused_commit_leaves_staging_counts_and_both_watermarks_unchanged`
  (a refused pass commit leaves the flushed watermark where it was);
  `durable_collect_tests.rs::ac7_the_fence_moves_only_after_a_sync_and_never_back`,
  `ac7_with_synced_passes_the_fence_is_the_raw_value_at_once`,
  `ac7_a_commit_between_the_fence_reads_is_not_published_before_a_sync`,
  `ac7_over_a_store_without_counters_the_fence_is_the_raw_value`,
  `ac7_the_fence_does_not_wait_on_a_pass_inside_its_engine_write`. Additionally
  exercised by the `wal_harness` frame oracle (O2) via `ac3_ac14_baseline_coverage_and_timing`.
  The kernel's interleavings are searched with shuttle in `seq_fence_interleavings.rs`:
  `seq_fence_exhaustive_one_writer_one_reader` (every interleaving of one write and one read, with
  no sync among them), `seq_fence_pct_coalescer_two_readers` and
  `seq_fence_pct_writers_readers_syncer` (seeded random schedules of larger task sets, not
  exhaustive). Every execution closes, once its tasks have ended, with one sync (over an inner store
  with commit counters) and one read, which must return the number of assigned sequences. So a held
  value is published while other tasks run only in the random schedules; the exhaustive search
  publishes one only in that closing read. Mutant evidence: these searches went red on a counter
  bumped outside the pending lock (a value above an unresolved sequence, and a published value over
  an uncovered commit), on a publication that may go down, on commit counters read before the raw
  value and on a held value published without its durable point (each a published value over an
  uncovered commit), on a read that returns the raw value in place of the published one (a returned
  value above every published one), and on a resolve that does nothing (the closing read stays
  behind);
  `write_behind.rs::hard_flush_completes_with_a_poisoned_pending_seqs_lock` went red on a kernel
  lock that does not recover from poison, and
  `ac7_the_fence_moves_only_after_a_sync_and_never_back` on a `flushed_watermark` that ignores the
  inner store's counters. Scope of the searches: the kernel's interleavings under sequential
  consistency, not memory orderings; the callers' order around it (assign before enqueue, commit
  counted before resolve) is modelled, not searched.
- **Violation consequence:** a tombstone pruned while its bytes are still RAM-only → resurrection
  after crash.
- **Discovered by:** SPEC-330.
- **Status:** decided, **enforced**.

### TG-WB-002: A crash rebuilds write-behind pending state solely from the durable WAL

- **Scope:** `WriteBehindDataStore` boot / `ensure_wal_seeded` across an incarnation boundary.
- **Statement:** an unclean crash discards ALL in-memory write-behind state (staging buffer,
  pending tracker, in-flight registry, seeded-partition set); the next incarnation reconstructs its
  pending/seeded state EXCLUSIVELY from `wal.unapplied(p)`, so no acked write depends on any
  in-memory structure surviving the crash. A partition boots empty and seeds lazily on first access.
- **Maintaining code:** `write_behind.rs` boot seeding (`ensure_wal_seeded` from `wal.unapplied`).
- **Enforcing test:** `wal_harness/cases.rs::ac2_crash_destroys_in_memory_state` asserts every
  non-first incarnation boots with an empty pending tracker before any op runs;
  `ac5_c12_empty_boot_seed_regression` proves the harness detects the blind-boot violation from
  generated cross-incarnation sequences, with a single-incarnation negative control.
- **Violation consequence:** a restart that trusts stale/absent in-memory state → the pending
  tracker boots blind, the watermark advances past un-applied frames, acked writes are lost (C12).
- **Discovered by:** SPEC-352 harness (built alongside the TG-WAL-003 crash-injection work).
- **Status:** decided, **enforced**.

### TG-WB-003: The inner store leads, never lags, the resolved frames; a pending OR key shares one slot cell

- **Scope:** `WriteBehindDataStore` over any inner `MapDataStore` — what a flush persists for a key
  relative to the WAL frames the write-behind has resolved — and the slot cell (`SlotCell`) a key
  whose latest pending entry is a `DelayedOp::StoreCell` shares between the engine, that entry, its
  staging slot and an in-flight flush.
- **Statement:**
  (a) The inner store's value for a key contains every mutation of that key whose frame the
  write-behind has resolved. It may also contain later mutations whose frames are appended but
  unresolved — recovery's in-order re-fold is idempotent over them (`TG-WAL-011`, `TG-OR-003`).
  (b) It may also contain mutations that were never framed: any in-place mutation whose op ended
  between the engine mutation and a successful append, whatever ended it (an append error, the
  shutdown gate, the capacity rejection, cancellation of the write, a crash), and in-place writes
  whose provenance owes no write-through. Every (b) mutation is un-acked and was already visible in
  memory, and OR re-application is idempotent, so a retry converges. A cancelled op never promotes
  its WAL sequence; while that sequence is `Appending`, the flushed watermark does not pass it
  (true before and after TODO-672 items 1–2 make the append cancel-safe).
  (c) For a key whose latest pending entry is a `StoreCell`, ONE cell is shared by the engine
  (while resident), that entry, its staging slot and any in-flight flush. Eviction or removal drops
  only the engine's reference; re-adoption (the materialize step of `update_in_place`, `get`'s load)
  re-inserts the SAME cell, and only through the generation-checked insert (`TG-OR-007`); a flush
  encodes the cell's state at flush time under the cell lock; a non-cell writer (`add()`, or engine
  `put` on a shared cell) never mutates the cell; the cell is freed when its last reference drops.
- **Maintaining code:** `write_behind.rs` — `add_with_witness` enqueuing and staging the caller's
  cell (`DelayedOp::StoreCell`, `StagedValue`), `load_slot` answering `Loaded::Cell`,
  `persist_entry` encoding the cell under its lock (`add_encoded`, else one clone into `add`),
  `hard_flush`; `hashmap.rs` — `Arc<SlotCell>` slots, `put_if_absent_at` / `update_in_place`
  adopting a `SlotInit::Cell`, `remove` / `remove_if` dropping only the engine's `Arc`;
  `default_record_store.rs` — `WriteSource::Cell` on the write-through, `load_slot` in the
  materialize loop and in `get`.
- **Enforcing test:**
  R6 (simulation, node failure, both `or_delta_wal` settings):
  `sim::or_delta_recovery::tests::a_flush_that_leads_an_unresolved_frame_recovers_to_the_partition_converged_state`,
  `sim::or_delta_recovery::tests::an_evicted_pending_key_re_adopted_before_its_flush_recovers_to_the_partition_converged_state`.
  Re-adoption shares the cell — AC-2b and AC-2d together:
  `storage::impls::default_record_store::tests::materialize::an_or_add_adopts_the_staged_cell_of_an_evicted_pending_key`
  (AC-2b: the cell taken BEFORE the eviction is `Arc::ptr_eq` to the slot after the OR_ADD, so it
  catches a re-adoption that copies the staged value into a new cell) and
  `storage::impls::default_record_store::tests::materialize::an_evicted_cell_is_re_adopted_while_its_flush_is_pending`
  (AC-2d: the engine's cell after `op2` is the queued entry's cell, and the flush persists
  old ∪ op ∪ op2; it catches a re-adoption that materializes a fresh cell beside the queued one,
  NOT a copying adoption — `op2` enqueues the copy it made, so the pointer check passes; AC-2b is
  the guard for that); `storage::impls::default_record_store::tests::materialize::a_get_adopts_the_staged_cell_until_the_flush_releases_it`
  (AC-2a: `get` adopts, the flush releases the queue and staging references, the cell is freed
  after a further eviction). (b), un-framed mutations (AC-2e):
  `storage::datastores::write_behind::prefix_watermark_proptest::an_unframed_mutation_after_a_pre_frame_append_error_is_unacked_and_idempotent`,
  `::a_write_after_the_shutdown_flag_is_refused_before_its_mutation` (the shutdown flag is
  decided at the admission now, so such a write leaves no un-framed mutation; one the flag
  overtakes after the admission is the case of the pre-frame append error above, TODO-992),
  `::an_unframed_or_remove_is_unacked_and_idempotent`,
  `::a_cancelled_append_never_lets_the_watermark_pass_its_sequence`,
  `::a_capacity_refused_in_place_op_is_not_applied_and_the_next_write_through_persists` (a
  refusal at the key bound now comes before the mutation, `TG-WB-011`, so it leaves no un-framed
  mutation: the refused op is absent after the next write-through and a crash).
  (a), lead-not-lag (AC-3):
  `storage::impls::default_record_store::tests::materialize::two_in_place_writes_with_a_flush_between_persist_both`,
  `storage::datastores::write_behind::prefix_watermark_proptest::a_flush_racing_an_in_flight_op_persists_every_resolved_frame`
  (asserted against the WAL's resolved set). Flush of a cell to a non-encoding inner store (AC-6):
  `storage::datastores::write_behind::tests::a_non_encoding_inner_receives_each_flushed_cell_once_with_its_current_value`
  (one `inner.add` per flushed entry, carrying the cell's value at flush time).
- **Violation consequence:** (a)/(b) — a flush that encodes a stale cell, or skips a pinned cell on
  eviction, leaves the inner store behind a resolved frame whose WAL segment may then be collected:
  acked OR ops lost after a crash. (c) — a copy where the design shares a cell reintroduces the
  per-op whole-record copies the cell removes (engine, queue, staging), and a cell mutated by a
  non-cell writer, or re-inserted without the generation check, can resurrect a removed value.
- **Discovered by:** SPEC-373b (carve 9c part b — one slot cell per key).
- **Status:** decided, **enforced**.

### TG-WB-004: No write-behind queue shard guard is held across an await

- **Scope:** every guard on `queues` (the per-partition write-behind queue map, a `DashMap`) in
  `write_behind.rs`.
- **Statement:** a `queues` shard guard never lives across an `.await`. A store refusal therefore
  never blocks a synchronous `queues` access — a client write, a remove, the stall watchdog — for
  longer than a synchronous critical section.
- **Maintaining code:** `write_behind.rs` `put_back`, which a flush pass calls for an entry the
  store refused and for every entry it did not attempt when a store-wide hold began: the entry is
  put back on its queue in one statement, so the guard is a temporary. The refusal branch awaits
  nothing — the flush task keeps the store-wide hold, and a later pass takes the entry again
  (`TG-WB-009`) — so at this site the statement holds by construction.
- **Enforcing test:** `write_behind.rs::the_queue_shard_is_free_during_a_retry_backoff` — a write to
  the partition of a refused entry, while that entry waits for the hold to end, must complete
  within 1000 ms. With no await left in the refusal branch the test no longer discriminates at
  that site; it is kept as a guard. Two more enforcers cover other parts; the table below says
  which covers what.
- **Violation consequence:** the node stops. The flush task sleeps on a timer while it holds the
  shard lock; the stall watchdog (or any writer of that partition) blocks a runtime worker on the
  lock; if that worker was the one driving the runtime's timer and I/O driver, the timer never
  fires and the lock is never released. No new connection is answered, nothing is logged and
  SIGTERM is ignored — signals are delivered through the same driver — so the process has to be
  killed. Measured with the store refusing from the start and the default configuration: 5 of 5
  runs hung before the fix, 5 of 5 healthy after it.
- **Measured scope:** a refusal injected into the embedded (redb) backend, one or two refused
  keys. In that case the node keeps answering reads and new connections and exits on SIGTERM
  (2 ms to 1.46 s, measured before refused entries were retried until stored; the times were not
  measured again). This row
  states that the node does not hang on a store refusal; it does not state that the node is
  otherwise unaffected by one — see "After a store refusal" below.
- **Discovered by:** SPEC-381a wave A0 (rollback testing); fixed and catalogued by SPEC-382.
- **Status:** decided, **enforced** — at the one site the test covers and for the guard shapes the
  lint reports; see the blind spots.

| Enforcer | What it covers | Where it runs |
|----------|----------------|---------------|
| `the_queue_shard_is_free_during_a_retry_backoff` | ONE site: where a flush pass puts a refused entry back on its queue. It no longer discriminates at that site: the pass does not await in the refusal branch any more, so there is no await left there for a guard to be held across. Kept as a guard. No other `queues` guard, no other map | CI (`cargo test`) |
| lint gate: `clippy::await_holding_invalid_type` over the type list in the root `clippy.toml`, and `clippy::await_holding_lock` | WIDER than the statement: every listed DashMap/DashSet guard type in every target of both workspace crates — within the shapes the table below shows it reports | CI (`cargo clippy`) |
| `tests/integration-rust/store-refusal-liveness.test.ts` | the CONSEQUENCE at node level for a store refusal — reads and new connections answered, clean exit on SIGTERM within 15 s. No site in particular. Its `STORE-DOWN-FROM-START` arm is the one that goes red under the default configuration on a binary without the fix. The file has six arms. What the arms assert about the refused write itself — it stays readable, a retry warning is logged, it reaches the store once the store accepts again, and it is read back from a second process after a SIGTERM during the refusal — belongs to `TG-WB-009`; the last arm, `REFUSAL-LIFTED-UNDER-LOAD`, refuses six load keys while they are still being written and belongs to `TG-WB-005` | local only (`pnpm test:integration-rust:liveness`) — left out of the default `pnpm test:integration-rust` run, locally and in CI, because it needs a second server build with the `fault-injection` feature (TODO-770) |

**After a store refusal — what this invariant does not cover.** Before the fix the node hung
within seconds of a refusal, so none of the states below was reached in practice. They are
reachable now. None of them is a violation of the statement above.

- **Write-behind accounting no longer leaks after a refusal.** This gap is closed: a refused
  entry that meets a newer write of its key is retired into that write, with its count, its
  entry sequence and its WAL sequences all disposed of. The contract, its one-writer-per-key
  precondition and what it still leaves out are in `TG-WB-005`.
- **A refused write is retried until the store takes it.** It is not given up on and does not
  wait for a restart: the entry stays buffered, with its entry sequence pending and its WAL
  sequences `Live`. For as long as the store refuses it, the tombstone fence and the partition's
  WAL watermark stay below it, the partition's WAL is not collected and, under continued writes,
  the watchdog reports `AbandonedWrite`. The schedule, its bounds and what it leaves out are in
  `TG-WB-009`.
- **Shutdown can take the full `TOPGUN_WRITEBEHIND_SHUTDOWN_TIMEOUT_MS`.** Measured before
  refused entries were retried until stored, with 40 refused entries and the retry ladder of
  that time: 30.00 s, the whole timeout. Not measured again since. The cause named then — the
  flush loop slept a backoff per refused entry — is gone: a pass no longer waits on behalf of an
  entry. What a shutdown costs against a store that still refuses is one store call per buffered
  entry (`TG-WB-009`, "Not claimed").

**What the lint reports — measured examples, not an exhaustive list** (clippy 0.1.93; one fixture
per shape, each holding a guard across an await). A shape that is not in this table was not
measured; do not read it as reported.

| Shape | Reported |
|-------|----------|
| `let g = map.get(&k).unwrap();` — a `Ref` binding | yes |
| `let e = map.entry(k);` — an `Entry` binding | yes |
| `let it = map.iter();` — an `Iter` binding | yes |
| `let g = set.get(&k).unwrap();` — a `DashSet` `Ref` binding | yes |
| a guard that is a temporary of the awaiting statement | yes |
| `let g = map.get(&k);` — an `Option<Ref>` binding | **no** |
| `match map.get(&k) { Some(ref r) => { ….await } None => {} }` | **no** |
| `if let Some(r) = map.get(&k) { ….await }` | yes |
| `if let Some(v) = map.get(&k).as_deref() { ….await }` | **no** |
| `let g = map.try_get(&k);` — a `TryResult` binding | yes |
| `let Some(g) = map.get(&k) else { return };` | yes |
| `match map.get(&k) { Some(r) => { ….await } … }` — a by-value binding, unlike the `ref r` row above | yes |
| `if let Some(mut q) = map.get_mut(&k) { ….await }` | yes |
| a `std::sync::Mutex` or `parking_lot::Mutex` guard (`await_holding_lock`) | yes |
| `for k in map.iter().map(\|e\| *e.key()) { ….await }` — an iterator adaptor as the `for` iterable | **no** |
| `let it = map.iter().filter(..).map(..);` — an iterator adaptor binding | **no** |
| `let found = map.iter().find(..);` — an `Option<RefMulti>` binding | **no** |
| `let v: Vec<_> = map.iter().collect();` — a `Vec<RefMulti>` binding | **no** |
| `let g = map.get_mut(&k);` — an `Option<RefMut>` binding | **no** |
| `(map.get(&k).unwrap(), 1u8)` — a guard inside a tuple | **no** |
| a struct field holding a `Ref` | **no** |

**Blind spots.**

- The lint reports a guard only when a value of a listed type is itself alive across the await.
  Wrap the guard in anything else — an `Option`, a `Vec`, a tuple, a struct, an iterator adaptor
  over `iter()`, including an adaptor used as a `for` iterable — and it passes unreported. The
  rows marked **no** above are examples of that, not the whole set.
- The unreported shapes were looked for by reading, twice, and by no gate. First, every `get` /
  `get_mut` / `try_get` / `try_get_mut` / `iter` / `iter_mut` / `try_entry` call on a DashMap or
  DashSet name in both crates was classified (326 calls, none live across an await). Second, a
  text scan during review looked for the wider set — an accessor call in a `let` / `if let` /
  `while let` / `match` / `for` head with an await in scope, an iterator adaptor binding, a
  function returning a guard type — and found no instance. Nothing re-runs either reading, so a
  new guard of an unreported shape is not caught by any gate.
- Both readings key on declared names. They do not see a receiver reached through a method call
  or a field path whose last segment is not a declared DashMap/DashSet name, or macro-generated
  code.
- `for` loops. A `for` over an iterator adaptor is measured as not reported (table above). A
  plain `for … in &map` or `for … in map.iter()` was not measured, so nothing is claimed for it;
  the first reading did not look at `for … in &map` or at `entry(..)`.
- A guard held across a blocking call that is not an `.await`.
- A guard moved into a closure capture: the lint matches the type's path. Not measured.
- A hand-written `Future::poll`.
- Code that is not compiled on the CI platform or under any enabled feature.
- Lock types that are not listed: redb transactions, `arc_swap` and `quick_cache` guards
  (TODO-767).
- The blocked side. A synchronous `queues.get` on a runtime worker is legal and stays legal; the
  invariant only forbids the holder from suspending. A shutdown path that does not depend on the
  runtime driver is TODO-767.

### TG-WB-005: Every write-behind entry that leaves a queue or a flush batch is accounted

- **Scope:** `WriteBehindDataStore` — the pending counter (`pending_count`), the buffered-bytes
  counter (`buffered_bytes`), the entry-sequence set (`SequenceFence`'s `pending`) and the per-partition
  WAL-sequence tracker, on a node that is not shutting
  down and whose flush task is alive.
- **Precondition — upheld by `TG-KEY-001`:** the predicate below is proven for one writer per
  `(map, key)` at a time. For record keys that is what `TG-KEY-001` states: every write of a
  record, the LWW PUT path included, holds the record's per-key writer, so two paths can no
  longer write one key concurrently. A caller that writes this store directly, not through the
  record store, is outside `TG-KEY-001` and has to exclude a second writer of its key itself;
  the one known exception, the cursor-forget fallback, has no production caller (TODO-777). One
  deterministic test still runs an interleaving of two writers BELOW the per-key writer (listed
  below). That is evidence for accounting under that one interleaving, not a proof for
  concurrent writers in general.
- **Not claimed:** which VALUE the store keeps. That is the subject of `TG-KEY-001`, with its
  own exclusions, and this row adds nothing to it — in particular nothing for maps with
  automatic embeddings. What the carry below needs is stated here because it is why the
  precondition matters. Carrying a retired entry's WAL sequences onto the queued entry is safe
  only if the queued entry covers the retired one, which means it is the newer write of the key
  — the one-writer precondition. If two writers broke it and the queued entry held the OLDER
  value, storing that entry would resolve the newer write's frame although the newer value was
  never stored, and a restart would recover the older value. Nothing in the write-behind store
  can tell the two cases apart: an entry does not carry the value's own timestamp, and a later
  arrival with an older value has the higher entry sequence. The precondition is upheld by
  `TG-KEY-001`, so a record writer can no longer produce the case in which the queued entry
  holds the older value.
- **Statement:** an entry leaves a partition queue or a flush batch only through a site that
  disposes of all three: its count (and with it its byte charge), its entry sequence, and its
  WAL sequences. The byte counter is the sum of the `charge` of every queued entry and every
  entry a pass holds; it moves only where the count moves — the one insert site `enqueue` (a
  new key adds its charge; a coalesce adds the new charge and releases the replaced one),
  `settle_stored` and a superseded `put_back` — and returns to 0 whenever the count does. A
  charge belongs to its entry's value: a retirement or a coalesce never moves it to another
  entry. The exits are
  the success terminal (the store accepted the entry: all three resolved), the retirement into a
  queued newer write of the same key, and the shutdown drain. "Abandoned with the `Abandoned`
  tag" is true only of the shutdown drain, which is outside the scope above; on a running node
  no WAL sequence is abandoned. An entry the store refuses goes back on its queue and has left
  nothing: its count, its entry sequence and its WAL sequences stay as they were
  (`TG-WB-009`). The retirement happens when an entry that is put back — after a refusal, or
  un-attempted when a store-wide hold began — finds a newer write of its key on the queue: the
  count goes down by one, the entry sequence is resolved, and the WAL sequences move to the
  newer entry under the same shard lock, so they resolve when its commit returns and are
  replayed at boot if it never does. Nothing suspends between the store's answer and the end of
  the put-back, so a cancelled flush task cannot leave it half done. A flush batch is one pass,
  and a pass holds at most `L = 1000` entries or 8 MiB of encoded values (the first entry taken
  whole); the entries it does not take stay queued, untouched. With `C = capacity > 0` this
  bounds the count: `pending_count <= C - 1 + W + H` and `H <= min(L, C - 1 + W)` (`TG-WB-006`,
  "Not claimed", `capacity` as a hard limit). Every
  commit of a pass settles its entries only after the store accepted it; a refused commit
  changes no entry's state before the refusal is handled (`TG-WB-009`).
- **Mechanical predicate:** once the store accepts writes again and the write-behind store is
  idle — no entry is queued AND the flush loop is between passes, holding no drained batch
  ("every queue empty" alone is not idle: the loop may hold a batch it has just drained) —
  `pending_operation_count() == 0`, the buffered bytes are 0, `flushed_watermark() == assigned_write_sequence()`, no
  WAL sequence is `Live`, no WAL sequence is `Abandoned`, and the inner store holds the last
  acknowledged operation of every key.
- **Maintaining code:** `write_behind.rs` — `PartitionQueue::retire_into_queued`, called from
  `reinsert_front`, which `put_back` calls for an entry the store refused and for every entry a
  pass did not attempt when a hold began; `settle_stored`, the one success terminal; `enqueue`,
  the one insert site of `add`, `remove` and `remove_all`.
- **Enforcing test:** `prefix_watermark_proptest.rs::interleaved_refusals_and_writes_to_one_key_leave_nothing_unaccounted`
  (property: refusals, accepts, writes and removes of one key in generated order, 64 cases) and
  `write_behind.rs::a_refused_entry_superseded_by_a_newer_write_is_retired_into_it`. Both run in CI
  (`cargo test`). The table below lists the others and what each one covers.
- **Violation consequence:** all three last until the node is restarted. The write buffer loses
  one slot per dropped entry, because the capacity check reads the inflated counter. The cleanup
  of deleted records stops for the whole store, because the flushed watermark it waits for no
  longer advances. That partition's write-ahead log is not collected, and the stall watchdog
  reports `TrackerLeak`. No acknowledged write is lost: the newer entry carries the value and
  the pinned frame is replayed at boot.
- **Discovered by:** the SPEC-382 implementation review (TODO-773); fixed and catalogued by
  SPEC-383.
- **Status:** decided, **enforced** — under the one-writer precondition above, which
  `TG-KEY-001` upholds for record keys.

| Enforcer | What it covers | Where it runs |
|----------|----------------|---------------|
| `interleaved_refusals_and_writes_to_one_key_leave_nothing_unaccounted` | the predicate, for one key and one writer, over generated orders of refusals and writes, after one fixed order with more refusals than the retired retry limit allowed; no sequence may be `Abandoned` and the inner store must hold the last operation | CI (`cargo test`) |
| `a_refused_entry_superseded_by_a_newer_write_is_retired_into_it` | the retry path, one fixed order: counter, watermark, WAL sequences, watchdog class | CI (`cargo test`) |
| `a_write_in_the_flush_window_then_a_refusal_leaves_nothing_unaccounted` | the retry path at its smallest: one write in the flush window, one refusal | CI (`cargo test`) |
| `a_superseded_retry_entry_stays_replayable_until_its_survivor_is_durable` | WHY the WAL sequences are carried and not resolved at once: with a second key in the same partition, a crash before the newer entry is durable must still replay the retired frame | CI (`cargo test`) |
| `a_subsuming_write_over_a_survivor_resolves_the_carried_sequences` | a later write that subsumes the newer entry resolves the sequences that entry carried. Also WHEN the retirement is accounted: while the hold its refusal started is still in force, the count and the flushed watermark already have their settled values | CI (`cargo test`) |
| `a_refused_entry_with_a_queued_newer_write_is_retired_into_it` | the retirement with the newer write already queued when the store refuses: the refused entry is not tagged `Abandoned`, and the key becomes durable through the newer write | CI (`cargo test`) |
| `a_retired_delta_entry_stays_replayable_until_its_survivor_is_durable` | WHY the sequences are carried for a delta frame too: the newer entry stays queued with both sequences `Live` across refused passes while a second key of the same partition is stored by a pass the 8 MiB limit cut; a crash before the newer entry is durable must still replay the retired frame | CI (`cargo test`) |
| `a_retired_entry_hands_its_earlier_due_time_to_the_queued_write` | the queued entry takes the earlier due time of the two, so a key rewritten during an outage keeps its flush schedule | CI (`cargo test`) |
| `buffered_bytes_equal_the_live_charges` | the byte counter, over generated adds, in-place cell write-throughs, removes, `remove_all`s, rewrites, refusals and accepts against a refusing-then-accepting inner store, and a pass parked inside its commit that holds its batch across the following steps and then settles — accepted, put back, or retired into a newer write of its key that came meanwhile (a superseded put-back): after every step the counter equals the queued charges plus the charges of the held batch; at idle both counters are 0 | CI (`cargo test`) |
| `buffered_bytes_follow_insert_coalesce_and_settle`, `a_rewrite_while_a_pass_holds_the_key_counts_both_until_each_settles`, `a_superseded_put_back_releases_the_retired_charge`, `an_in_place_write_is_charged_at_the_cell_cost` | each site that moves the byte counter, one fixed order each: insert, smaller and larger coalesce, settle; a rewrite of a key a parked pass holds; the release of a retired entry; an in-place write charged at its cell's cost | CI (`cargo test`) |
| `two_writers_of_one_key_interleaved_between_sequence_and_insert_leave_nothing_unaccounted` | NOT an enforcer of the precondition. Evidence for accounting only, under one interleaving of two writers that the precondition excludes. It asserts nothing about the stored value | CI (`cargo test`) |
| `tests/integration-rust/store-refusal-liveness.test.ts`, arm `REFUSAL-LIFTED-UNDER-LOAD` | the predicate at node level: six keys refused while they are still written; after the refusal is lifted every partition's WAL lag returns to 0 | local only (`pnpm test:integration-rust:liveness`), for the reason given under `TG-WB-004` (TODO-770) |

**Not covered.** Each of these is an exit the statement names but no test above reaches, or a
case outside the precondition.

- **Shutdown.** The flush task aborted at the shutdown timeout, the error, timeout and
  final-sweep exits of `hard_flush`, and a `hard_flush` future dropped mid-drain (TODO-768).
- **The flush task ending by a panic.** The node does not keep running: the store fails and the
  server binary exits non-zero (`TG-WB-006`).
- **A write cancelled inside the WAL append** (`TG-WB-003` (b), TODO-672).
- **Two concurrent writers of one key.** The writers of a record key are serialised above this
  store (`TG-KEY-001`), so it no longer meets them. One interleaving below the writer is still
  tested here, for accounting only. The case in which the carry would make the outcome after a
  restart worse (see "Not claimed") is covered by one test driven through the service that needs
  the writer: `two_routes_and_a_refused_flush_recover_the_later_stamp_after_a_crash`. A second
  one, `an_older_value_arriving_behind_a_refused_newer_one_does_not_win_after_a_crash`, shows
  that a write which arrives later behind a refused flush also carries the higher stamp, because
  its stamp is minted after its read of the previous value; that test passes without the writer.

### TG-WB-006: A write-behind flush task or stall watchdog that ends by a panic puts the store in a failed state: new writes are refused, on a WAL-backed store the dead batch stays replayable, and the server binary exits non-zero

- **Scope:** `WriteBehindDataStore` — its two background tasks (the flush task and the stall
  watchdog), its lifecycle state, `hard_flush` — and the shutdown path of the server binary
  (`bin/topgun_server.rs`). The store half holds for any embedder; the exit code is a property
  of the server binary only.
- **Statement:** when the flush task or the stall watchdog ends by a panic, the dying task
  itself, before its poll returns to the runtime, puts the store in a failed state and records
  which task failed and with what message. That happens in every lifecycle state, a shutdown
  already under way included, and the failed state is never left. From then on:
  - `add`, `remove` and `remove_all` return an error before a WAL sequence is assigned and
    before anything is appended to the WAL, so no write is acknowledged by a store that can no
    longer flush;
  - nothing resolves, abandons or re-queues the WAL sequences of the batch the dead flush task
    held. On a WAL-backed store those frames, and every later frame of the same partitions,
    stay in the unapplied window and are replayed at the next start, in ascending order
    (`TG-WAL-005`, `TG-WAL-010`, `TG-WAL-011`), so the replay ends on the newest value of a key;
  - `hard_flush` still drains and persists what is queued, syncs the WAL before each of its
    returns, reports how many entries it did not persist, and returns an error whose source is
    the recorded failure — whether the failure was recorded before it was called or while it
    ran;
  - the server binary reports not ready, runs its ordinary shutdown and ends with exit code 70
    when that shutdown completed, or 71 when the shutdown itself panicked or passed its
    deadline (30 s + the write-behind shutdown timeout + 10 s). The code is non-zero whichever
    came first, the panic or a stop signal: the binary reads the failure again after
    `hard_flush` has returned. A stop with no recorded failure still exits 0.
  The failed state has a second cause, an inner store that reports itself broken
  (`TG-WB-010`); for it exit code 72 replaces 70, and everything else above holds as stated.
- **Mechanical predicate:** once the poll of a panicked background task has returned, (a)
  `background_failure()` holds `Some` with that task and the panic message, and a second failure
  does not replace it; (b) the next `add`, `remove` or `remove_all` returns the failed-store
  error and the WAL saw no append for it; (c) after `hard_flush`, which returns `Err` with a
  `BackgroundFailure` as its source, `wal.unapplied(p)` still returns the dead batch's frames
  and every later frame of each partition `p` the batch touched; (d)
  `exit_code_for(Panicked, Completed) == 70` and `exit_code_for(_, PanickedOrOverran) == 71`, and
  the decision that feeds it is true whenever the stop was caused by a failure, or the record
  holds one, or the drain's result carries one.
- **Maintaining code:** `write_behind.rs` — `ObservedTask` (the wrapper both tasks are spawned
  through by `spawn_background_task`; it catches the unwind inside `poll`),
  `record_background_failure` (state, error line, counter and signal in one stretch with no
  await), the `Lifecycle` state read by the three write entries, `hard_flush`.
  `wal/mod.rs` — `Wal::sync`, `WalWriter::sync`. `bin/topgun_server.rs` —
  `store_failure_or_signal`, `apply_shutdown_cause`, `store_failed`, `exit_code_for`,
  `start_failure_deadline`, and the two `std::process::exit` calls after the drain.
- **Enforcing test:** `write_behind.rs::a_flush_task_panic_fails_the_store` and
  `write_behind.rs::a_stall_watchdog_panic_fails_the_store` — after the panicked task's poll has
  returned, the very next write is refused and `hard_flush` returns an error. Both run in CI
  (`cargo test`). The table below lists the others and what each one covers.
- **Violation consequence:** a node whose flush task has died keeps acknowledging writes that
  nothing will ever flush while the process lives, reports itself healthy, and on a later stop
  tells its supervisor "clean stop" with exit code 0. Operators see no line and no metric. The
  write buffer fills until the capacity check rejects writes for an unrelated-looking reason.
- **Visible to an operator:** one error line per failure
  (`write-behind background task panicked; the store refuses writes from now on`, fields `task`
  and `panic`), the counter `topgun_write_behind_background_task_panics_total{task}` (both
  `task` values render at 0 from the first scrape), `/health/ready` and `/healthz` at 503 while
  the stop runs (`/health/live` stays 200), and the exit code.
- **Discovered by:** a review of the exits `TG-WB-005` leaves uncovered; fixed and catalogued by
  SPEC-386.
- **Status:** decided, **enforced** — within the limits listed under "Not claimed" below.

| Enforcer | What it covers | Where it runs |
|----------|----------------|---------------|
| `a_flush_task_panic_fails_the_store` | a flush-task panic: the first write after the panicked poll returned is refused; `hard_flush` returns an error | CI (`cargo test`) |
| `a_stall_watchdog_panic_fails_the_store` | the same for a panic of the stall watchdog, on a WAL-backed store | CI (`cargo test`) |
| `a_flush_task_panic_is_observed_without_any_call` | the failure record holds the task and the panic text with no write and no `hard_flush` in between | CI (`cargo test`) |
| `a_flush_task_panic_is_logged_once_at_error` | exactly one error line, with both fields | CI (`cargo test`) |
| `a_background_task_panic_is_counted_by_task` | both counter series at 0 after construction; the `flush` series at 1 after the panic, the other still 0 | CI (`cargo test`) |
| `a_failed_store_refuses_add`, `a_failed_store_refuses_remove`, `a_failed_store_refuses_remove_all` | each write entry returns the failed-store error, the WAL saw no append, the pending count is unchanged | CI (`cargo test`) |
| `a_write_past_the_check_when_the_task_dies_is_drained_at_shutdown` | a write that passed the state check before the failure returns `Ok` and its value is persisted by the shutdown drain | CI (`cargo test`) |
| `the_dead_tasks_batch_stays_unresolved_through_shutdown` | on a real WAL: `hard_flush` completes with a non-zero pending count, the report carries the batch size, and the later frame of a key that is in both the batch and the drain is still unapplied | CI (`cargo test`) |
| `after_a_flush_task_panic_a_restart_holds_every_acked_write` | recovery over the same directory: every key holds its last acknowledged value — one key only in the dead batch, one only drained, one in both; an OR-Map key written with delta framing holds each tag once | CI (`cargo test`) |
| `hard_flush_syncs_the_wal_before_every_return` | `sync` is the last WAL call on the empty-queue return, the timeout-sweep return and the failed-store return | CI (`cargo test`) |
| `wal_writer_sync_leaves_no_unfsynced_frame` (`wal/mod.rs`) | under `batched`, after appends to two partitions and `sync`, neither active segment has an un-fsynced frame | CI (`cargo test`) |
| `a_stall_watchdog_panic_is_recorded_and_shutdown_still_drains` | a watchdog failure: the record names the watchdog, the flush task still stops on the shutdown signal, `hard_flush` drains everything, returns an error and reports nothing un-persisted | CI (`cargo test`) |
| `a_flush_task_panic_after_shutdown_began_is_still_a_failure` | the order "stop first, panic second" in the store: the failure is recorded, `hard_flush` returns the failed-store error, the parked batch stays unapplied | CI (`cargo test`) |
| `a_clean_stop_is_not_a_failure` | what is NOT a failure: `hard_flush` on a healthy store, a store with no WAL, the flush task aborted at the shutdown timeout | CI (`cargo test`) |
| `hard_flush_completes_with_a_poisoned_pending_seqs_lock`, `hard_flush_completes_with_a_poisoned_flush_loop_handle_lock`, `hard_flush_completes_with_a_poisoned_wal_tracking_cell_lock` | a lock poisoned by a panicking thread does not stop the shutdown path | CI (`cargo test`) |
| `the_capacity_pre_check_bound_is_the_stated_one` | the bound the capacity pre-check keeps while a flush pass holds a batch: re-writes of the held keys are accepted, a new key is rejected | CI (`cargo test`) |
| `distinct_new_key_writers_past_the_check_exceed_capacity_by_at_most_their_number` (`prefix_watermark_proptest.rs`) | the other term of the bound: writers of distinct new keys parked between the check and their insert are all accepted and the count ends at `capacity - 1` plus their number; and the boundary itself — a new key is accepted when the check reads `capacity - 1` and refused when it reads exactly `capacity` | CI (`cargo test`) |
| `a_flush_pass_holds_every_due_entry_whatever_the_batch_size` | below the pass limits (at most 1000 entries and 8 MiB of encoded values per pass) a pass takes every due entry out of every queue, with `batch_size` 1 and due keys in two partitions, two of them in one; the limits themselves are held by `write_behind_batch_tests.rs::b02_a_pass_takes_at_most_1000_entries_or_8_mib_and_the_first_entry_whole` | CI (`cargo test`) |
| `a_remove_of_a_key_that_is_not_buffered_is_refused_at_capacity`, `a_remove_all_of_a_key_that_is_not_buffered_is_refused_at_capacity` | the same check in `remove` and in `remove_all` (one key per call): accepted at `capacity - 1`, refused at exactly `capacity`, a buffered key accepted at `capacity` without being counted again | CI (`cargo test`) |
| the seven `bin_cause_*` tests (`bin/topgun_server.rs`) | the binary's decisions without a process: a failure puts the health controller in `Draining`; signal and a healthy store → 0; signal, then a failure in the record or in the drain's result → 70; failure and a completed shutdown → 70; a shutdown that did not complete → 71, with or without a recorded failure | CI (`cargo test`) |
| `the_failure_deadline_calls_its_exit_action_unless_cancelled` (`bin/topgun_server.rs`) | the deadline function: left alone it calls its exit action once with 71; cancelled, it never calls it | CI (`cargo test`) |
| `tests/integration-rust/flush-task-panic.test.ts` | the CONSEQUENCE at process level on a `fault-injection` build, the client connection open throughout: with one write after the panic sentinel the process exits 70 by itself; with a stream of writes the shutdown drain panics too and it exits 71; after each, a restart on the same data directory reads every acknowledged key | local only (`pnpm test:integration-rust:liveness`) — opt-in, not run in CI, for the reason given under `TG-WB-004` (TODO-770) |

**Not claimed.** Each of these is outside the statement, or is in it and rests on something
weaker than a test.

- **A deterministic panic.** Established by reading: boot replay calls the inner store directly
  and does not run the flush loop. A panic that originates inside the inner store's `add` or
  `remove` for a given record is met again at replay, on `main`, before the listener is bound:
  the node fails at every start. A panic that originates in write-behind's own code is not on
  the replay path. No quarantine policy exists (TODO-805).
- **A deterministic panic of the stall watchdog.** The watchdog is under the same policy as the
  flush task, so a watchdog panic that repeats at every start gives a crash loop caused by a
  diagnostic task, on a node whose flushing may work. It is not restarted in the process and not
  exempted (TODO-805).
- **Other background tasks.** The batched WAL fsync timer, the partition workers, the tombstone
  cursor worker and the rest are not supervised (TODO-804, which lists them).
- **A flush task or watchdog that returns without a panic** while the store is not shutting
  down (TODO-804).
- **Embedders other than the server binary.** The library serve path (`network/module.rs`) does
  not read the failure signal; a store embedded there refuses writes and returns `Err` from
  `hard_flush`, and nothing shuts the process down (TODO-804).
- **The inner store after a panic inside it.** Whether redb stays usable for the
  shutdown drain after one of its calls panicked was not established. If the drain panics, the
  process exits with 71.
- **Durability of the un-fsynced tail** when the shutdown panics or overruns under `batched`:
  the frames were written to the file; they are not fsynced.
- **The window between the state check and the failure is not empty.** A write that loaded the
  lifecycle state before the dying task stored it is acknowledged: its frame is in the WAL, and
  its entry is persisted by the shutdown drain or replayed at the next start.
- **The 503 at process level.** The health reaction is enforced by the `bin_cause_*` unit tests;
  an answer of 503 from a running process between the failure and its exit was not observed.
- **The deadline at process level.** The deadline is tested through its function, not on a
  process; the behaviour with a runtime that has stopped completely was not observed.
- **The order "state before the log line and the signal"** inside `record_background_failure`
  is pinned by reading the code, not by a test or a mutant.
- **`hard_flush` exits already tracked elsewhere** — the abort at the shutdown timeout, the
  error and timeout exits, a dropped `hard_flush` future (TODO-768).
- **`capacity` and `capacity_bytes` as hard limits.** Decided: there is no hard limit and none
  is planned. The one admission gate of every write path, `admit_write`, keeps two soft bounds,
  the key bound first; each call it refuses counts once in
  `topgun_write_behind_capacity_refusals_total`, under `bound="keys"` or `bound="bytes"`
  (`capacity_refusals_are_counted_on_every_write_path`, `capacity_refusals_are_counted_by_bound`);
  a `remove_all` is admitted or refused whole (`remove_all_is_admitted_or_refused_whole`), and a
  refusal stops at the first new key past the capacity
  (`a_refused_remove_all_stops_at_the_first_new_key_past_the_capacity`). The byte bound is
  `TG-WB-011`.
  With `C = capacity > 0` and `L = 1000`, the most entries one
  flush pass takes: `pending_count <= C - 1 + W + H` and `H <= min(L, C - 1 + W)`, so the count
  stays below `2 * (C + W)` and below `C + W + L`. `W` is a cohort, not an instant: the
  writes of distinct keys that were not buffered which the check admitted while
  `pending_count + n <= C`, and whose queue insert ran after the count reached `C`; `W >= 1`
  while any write is in progress, because the inserting writer is itself past its check. `H` is the number of entries the running flush pass holds whose key
  was re-written while the pass holds them; a pass holds the entries that were due when it
  began, at most `L` of them and 8 MiB of encoded values, and `batch_size` does not limit it. What changes with a
  store that refuses is not the bound but how long it is met: nothing leaves the buffer, so the
  count stays at the bound until the store accepts again, and for that long every write of a key
  that is not buffered is refused. **Precondition:** one writer per key (`TG-KEY-001`). The
  formula also rests on `TG-WB-007`: a key's staging slot exists only while an entry of the key
  is buffered, or while the key's writer is between staging the key and queueing its entry. The
  enforcers are the five capacity rows of the table above. Not covered: a panic between a
  write's staging and its queue insert leaves a key staged with nothing buffered, whose next
  write passes the check at any count (`TG-WB-007`, "Not claimed"; TODO-817).
  The byte bound, in charge units (a structural estimate of the stored encoding), with `B =
  capacity_bytes > 0` and `S_max` the largest charge of an admitted entry:
  `buffered_bytes <= B - 1 + W_b + H_b`, `W_b <= W × S_max` (the cohort of counter increments of
  writes admitted below `B` whose insert ran after the counter reached `B`, in-place writes
  admitted by `admit_in_place` included), `H_b <= min(L, N_held) × S_max` (the charges of held
  entries whose key was rewritten while the pass holds them; the 8 MiB pass limit is in encoded
  bytes and does not bound it). The counter
  under-counts the in-place growth of a cell under a provenance that owes no write-through
  (`Backup`, `Replication`, `Load`) until its entry settles, and a cell whose write-through's WAL
  append failed until the key's next write-through; it over-counts, on the safe side, a rewrite
  of an in-place key a pass holds, which charges the same cell twice until the held entry's
  terminal.
- **Which statements of the flush loop or of an inner store can panic.** Not enumerated; the
  tests inject one.
- **A stop started by a signal has no deadline of its own**, before this entry or after it. When
  a task panics during such a stop, the binary learns of it after `hard_flush` returned and
  exits 70 at once; nothing bounds that stop beyond what bounded it before (the shutdown timeout
  inside `hard_flush`, the 30 s wait for in-flight requests).
- **A panic of `hard_flush` itself on the signal path.** There `hard_flush` is awaited on
  `main`; its panic is a panic on `main` and the process exits 101, whether or not a failure was
  recorded. The code is non-zero; it is not 71. `exit_code_for` returns 71 for "no failure,
  shutdown panicked or overran", and no production call reaches that cell.
- **The order "signal, then panic" at process level.** It is enforced in the store by
  `a_flush_task_panic_after_shutdown_began_is_still_a_failure` and in the binary by the two
  `bin_cause_row_2*` tests; no process was run through it.
- **A failure recorded after the binary's last read.** A watchdog that panics after the binary
  read the record following `hard_flush` is not seen; the process exits 0. The same holds for a
  flush task whose panic coincides with its abort at the shutdown timeout: the shutdown does not
  wait for an aborted task. In every other case the flush task has ended before `hard_flush`
  drains.
- **The watchdog's path to the exit code at process level.** The watchdog reaches the exit only
  through the shared failure record; the store half is tested, and the process-level test
  injects its panic where an entry is persisted, which the watchdog never does. No process was
  run with a watchdog panic.
- **The two call sites in `main`** — the call of the deadline function and the read of the
  failure after `hard_flush` — are pinned by reading, not by a test or a mutant. The unit tests
  drive the functions, not their call sites; the only check of the wiring is the process-level
  test, which is local.
- **The dead batch on a store without a WAL.** `WriteBehindDataStore::new` builds a store with
  no WAL; there the dead batch's writes are lost at the exit. "Stays replayable" is claimed for
  a WAL-backed store only, which is what the two tests of the batch use.
- **`unpersisted_entries` is not the size of the dead batch.** It is the pending count, which
  also holds the entries the shutdown drain timed out or failed on.
- **The inner store after an exit that skipped its destructors.** Exit codes 70 and 71 are
  produced by `std::process::exit`, which does not close redb. What an
  unclosed redb file costs at the next start was not verified; the restarts of the process-level
  test observe it for two scenarios and no more.
- **What a client receives for a refused write.** The store's error maps to `internal`, 500,
  transient by reading; no test asserts it. The process-level test asserts only that the answer
  is not an acknowledgement and records what it was.

### TG-WB-007: A write-behind staging slot exists only while an entry of its key is buffered, or while the key's writer is between staging the key and queueing its entry

- **Scope:** `staging`, `queues` and the flush pass of `WriteBehindDataStore`; its three write
  entries (`add`, `remove`, `remove_all`); the two sites that clear a slot. The relation is
  stated for a node that is not shutting down and whose flush task is alive. For the shutdown
  drain only the clearing rule is stated.
- **Precondition:** one writer per `(map, key)` at a time (`TG-KEY-001`).
- **Statement:**
  1. A write stages its key directly before its queue insert. In a non-test build no statement
     lies between the `stage` call and the queue insert, the stretch from that call to the end
     of the insert has no await, and no lock taken earlier is held across it.
  2. Every site that removes a slot removes it after its entry was persisted, and only when the
     slot's sequence equals that entry's sequence: the success terminal of `flush_loop`, and the
     shutdown drain. An entry the store refuses keeps its slot (`TG-WB-009`). Without the
     comparison the drain would strip the slot of a newer write of the key, whether that write's
     entry is already queued or not.
  3. Therefore a slot for a key exists only while an entry of the key is queued or held by the
     running flush pass, or while the key's writer is between `stage` and its queue insert.
- **Mechanical predicate:** on an idle store — no entry queued and the flush loop between
  passes, in the sense of `TG-WB-005` — `staging` holds no slot.
- **Maintaining code:** `write_behind.rs` — `add_with_witness`, `remove`, `remove_all` (the
  order of the two steps), `stage`, `clear_staging_if_current`, `flush_loop` (its success terminal,
  `settle_stored`), `drain_for_shutdown`.
- **Enforcing test:** `write_behind.rs::a_pass_between_the_two_steps_of_a_new_key_write_leaves_no_slot_without_an_entry`,
  `write_behind.rs::a_pass_between_the_two_steps_of_a_coalescing_write_leaves_no_slot_without_an_entry`,
  `write_behind.rs::a_pass_between_the_two_steps_of_a_remove_leaves_no_slot_without_an_entry`,
  `write_behind.rs::a_pass_between_the_two_steps_of_a_remove_all_leaves_no_slot_without_an_entry`,
  `write_behind.rs::a_shutdown_drain_between_the_two_steps_of_a_write_keeps_slot_and_entry_together`,
  `write_behind.rs::a_write_completed_while_the_drain_persists_an_older_entry_of_its_key_keeps_its_slot`
  and `write_behind.rs::ac8_flush_does_not_clear_newer_coalesced_staging`. All run in CI
  (`cargo test`). The table below says which form each one covers.
- **Violation consequence:** a key staged with nothing buffered passes the capacity check at any
  count, and each occurrence leaves one such key until it is written again, so the excess over
  `capacity` has no bound. The slot's memory is not returned by eviction. The slot stays in
  every scan and Merkle overlay, and a read of the key is answered from it instead of from the
  store.
- **Discovered by:** the audit of the previous write-behind work (the capacity bound of
  `TG-WB-006`), which reached `pending_count` 4 against a capacity of 1 through this
  interleaving; fixed and catalogued here.
- **Status:** decided, **enforced** — within the limits listed under "Not claimed" below.

| Enforcer | What it covers | Where it runs |
|----------|----------------|---------------|
| `a_pass_between_the_two_steps_of_a_new_key_write_leaves_no_slot_without_an_entry` | a new key: a flush pass between the two steps of an `add`; at rest `staging` is empty, and the key's next write is refused at capacity | CI (`cargo test`) |
| `a_pass_between_the_two_steps_of_a_coalescing_write_leaves_no_slot_without_an_entry` | a coalescing write: the pass persists the older entry of the key while the newer write is between its two steps; the newer write keeps slot and entry, and after shutdown `staging` is empty | CI (`cargo test`) |
| `a_pass_between_the_two_steps_of_a_remove_leaves_no_slot_without_an_entry` | the same for `remove` | CI (`cargo test`) |
| `a_pass_between_the_two_steps_of_a_remove_all_leaves_no_slot_without_an_entry` | the same for one key of a `remove_all` | CI (`cargo test`) |
| `a_shutdown_drain_between_the_two_steps_of_a_write_keeps_slot_and_entry_together` | the shutdown drain between the two steps of a write of a queued key: slot and entry carry the same sequence afterwards and a read answers the newer value | CI (`cargo test`) |
| `a_write_completed_while_the_drain_persists_an_older_entry_of_its_key_keeps_its_slot` | the shutdown drain around its own store call: a write that completes while the drain persists the older entry of its key keeps its slot and stays readable | CI (`cargo test`) |
| `ac8_flush_does_not_clear_newer_coalesced_staging` | the sequence comparison itself: `clear_staging_if_current` leaves a slot of another sequence | CI (`cargo test`) |

**Not claimed.**

- **A panic of the writer between `stage` and the queue insert.** It leaves a slot with nothing
  buffered, until the key is written again or the node restarts. And on every base, before this
  entry and after it, a panic of the writer after its entry sequence is assigned leaves that
  sequence pending, which holds the flushed watermark until a restart. Which statements there
  can panic was not enumerated. Both are tracked in TODO-817.
- **Two concurrent writers of one key.** Outside the precondition. The queue may hold the lower
  sequence while staging holds the higher, and no terminal then clears the slot.
- **Entries a shutdown gives up on.** The entries a shutdown drain gives up on at its timeout,
  and the batch a dead flush task held (`TG-WB-006`), keep their slots on a store that is
  exiting.
- **A write that reaches its queue insert after the shutdown drain's last look at the queues.**
  It stays queued and is not persisted by that process. On a WAL-backed store its frame replays
  at the next start; on a store without a WAL the write is gone.
- **That a test or a CI lint holds "no await in the stretch".** It is held by a predicate over
  the source run when the change was accepted, and by the comment-contract in the code. A later
  edit that adds an `.await` or a held lock between `stage` and the queue insert is caught by
  nothing automatic.

### TG-WB-008: A resumable value scan through the write-behind store over an inner store that declares its scan order emits a key in at most one batch

- **Scope:** `scan_values` / `scan_values_batched` of `WriteBehindDataStore` for a primary scan
  over an inner store that declares a scan order (`MapDataStore::scan_order`) — the engine
  store's `PARTITION_THEN_KEY` declaration, which the RocksDB store makes in production (and the
  redb store until TODO-946).
- **Preconditions:** the inner store upholds the four clauses of the declaration's contract,
  stated over the positions of its `ScanOrder`; the
  caller passes each returned cursor back unchanged, once, in order, with the same map; one
  writer per `(map, key)` (`TG-KEY-001`).
- **Statement:**
  1. The position ranges of the batches of one scan tile the position space of the declared
     order: each batch covers the keys whose position is above the position of the cursor it was
     resumed from, up to and including the position of the cursor it returns.
  2. A key is emitted in at most one batch, at most once.
  3. A key that, from the start to the return of the call covering its range, always has a
     staging slot holding a value or a durable row, and no staged delete, is emitted once.
  4. A staged delete is emitted nowhere.
  5. Over a store that declares a scan order, a batch with rows whose cursor's position is not
     the position of its last row fails the scan call.
- **Maintaining code:** `map_data_store.rs` — `ScanOrder`; `write_behind.rs` —
  `overlay_scan_batch`, the two scan bodies (snapshot before the inner read), `flush_loop` and
  `drain_for_shutdown` (row before slot); `engine_store.rs` — the partition scan (`scan_from`)
  and `PARTITION_THEN_KEY`, which `scan_order` declares.
- **Enforcing test:** `write_behind.rs::a_staged_key_whose_durable_row_is_in_a_later_batch_is_emitted_once`,
  `write_behind.rs::a_staging_only_key_is_emitted_in_the_batch_whose_key_range_holds_it`,
  `write_behind.rs::a_key_flushed_between_two_batches_is_emitted_once`,
  `write_behind.rs::a_key_written_behind_the_scan_position_is_not_emitted_and_one_written_ahead_is_emitted_once`,
  `write_behind.rs::a_rowless_batch_with_a_cursor_still_covers_its_key_range`,
  `write_behind.rs::a_cursor_that_is_not_a_key_fails_the_scan_of_a_key_ordered_store`,
  `write_behind.rs::a_staged_key_whose_durable_row_is_in_the_first_batch_is_emitted_once`,
  `write_behind.rs::staging_only_keys_over_an_empty_durable_map_are_emitted_once`,
  `write_behind.rs::a_staged_delete_is_emitted_in_no_batch`,
  `write_behind.rs::a_key_flushed_while_its_batch_is_being_read_is_still_emitted`,
  `write_behind.rs::a_key_being_flushed_is_emitted_once_before_and_after_its_row_is_durable`,
  `write_behind.rs::a_key_flushed_while_a_resumed_batch_is_being_read_is_still_emitted`,
  `write_behind.rs::a_resumed_scan_given_a_cursor_that_is_not_a_key_fails`,
  `write_behind.rs::a_cursor_returned_by_a_resumed_batch_that_is_not_a_key_fails_the_scan`,
  `write_behind.rs::a_cursor_below_the_one_a_batch_was_resumed_from_fails_the_scan`,
  `write_behind.rs::a_declared_order_cursor_past_the_last_row_of_the_first_batch_fails_the_scan`,
  `write_behind.rs::a_declared_order_cursor_past_the_last_row_of_a_resumed_batch_fails_the_scan`,
  `write_behind.rs::a_cursor_that_is_not_a_key_passes_through_while_nothing_is_staged_for_the_map`,
  `write_behind.rs::over_a_store_that_does_not_declare_key_order_a_staged_key_with_a_later_row_is_still_emitted_twice`
  (pins the order-free rule over a store that does not declare a scan order, double emission
  included — the open defect, not wanted behaviour),
  `redb.rs::scan_values_returns_rows_in_the_declared_order_and_each_cursor_stands_for_the_last_key_of_its_batch`,
  `redb.rs::the_redb_store_declares_its_scan_order` (re-asserted for the data-directory store:
  it declares `PARTITION_THEN_KEY`),
  `engine_store_tests.rs::s28_a_write_behind_scan_over_the_engine_store_emits_a_key_at_a_partition_boundary_once`
  (on the `mem`, `redb` and `rocksdb` arms),
  `write_behind.rs::a_staged_key_at_a_batch_boundary_between_partitions_is_emitted_once`,
  `map_data_store.rs::key_bytes_order_positions_are_the_key_bytes_and_reject_a_cursor_that_is_not_utf8`,
  `processors.rs::a_bounded_scan_returns_a_staged_non_resident_key_once`,
  `processors.rs::a_bounded_scan_returns_a_key_written_after_the_resident_snapshot_once`,
  `topgun_server.rs::the_store_the_binary_selects_for_redb_emits_a_staged_key_once_under_write_behind`.
- **Not claimed:** the scan is not a snapshot; "once" is about the key, not about the value at
  the start of the scan; a key written after its range was passed is not emitted by that scan; a
  key deleted during the scan; an inner store that does not declare a scan order —
  none of the shipped stores; the test double that does not is the one this row was measured
  against; a wrapper between the write-behind
  store and a store that declares a scan order and does not forward the declaration; order of
  rows inside a
  batch; backup scans; two interleaved scans; `enumerate_leaves`; the order of the shutdown drain
  being held by a test; a batch without rows that returns a cursor is not checked against
  clause 5 (TODO-856).

### TG-WB-009: A write-behind entry the store refuses is retried on a schedule and is never dropped

- **Scope:** the flush task of `WriteBehindDataStore` on a node whose flush task is alive and
  whose inner store has not reported itself broken (`TG-WB-010`): the flush pass — its selection
  and its one commit — what it does with a refused commit, and the store-wide hold; and the
  shutdown drain's retry of a refused commit. Below, `B = backoff_base_ms`,
  `K = backoff_cap_ms`, `I = flush_interval_ms`, and `L = 1000`, the most entries one pass takes;
  the numbers are for the defaults (500, 5000 and 100 ms, and no write delay:
  `write_delay_ms = 0`) and for store calls that return promptly, unless a clause says otherwise.
- **Precondition:** one writer per `(map, key)` at a time (`TG-KEY-001`).
- **Statement:**
  1. **Nothing is dropped.** An entry of a refused commit goes back to its queue with its staging
     slot, its count, its entry sequence pending and its WAL sequences `Live`, and a later pass
     attempts it again; the number of attempts is not limited. No branch of the flush task clears
     a staging slot, lowers the count, resolves an entry sequence or abandons a WAL sequence for an
     entry the store refused. The only other outcome of a put-back is the retirement into a queued
     newer write of the same key (`TG-WB-005`).
  2. **The pass.** With `write_delay_ms = 0` (production) every queued entry is due: `store_time`
     orders a pass but does not decide whether an entry is due (`due_deadline`). A non-zero
     `write_delay_ms` (tests and benches only) holds an entry back until
     `store_time <= now − write_delay_ms` on the wall clock. A pass takes the due entries in
     `(store_time, sequence)` order up to `L` entries or 8 MiB of encoded values, whichever comes
     first (the first entry taken is admitted whole whatever its size), and commits them in that
     order in one store call. A rewrite of a queued key keeps the key's `store_time`, so its place.
     A pass never waits on behalf of an entry. A pass whose selection a limit cut, that stored
     something while the store is neither held nor broken, is followed by the next pass without
     the interval sleep; after any other pass the loop waits the interval or an explicit flush.
     Below the limits a pass takes every due entry.
  3. **The store-wide hold.** A commit the store refuses with an error not classified
     `StoreBroken` puts every entry of the pass back untouched — no entry is singled out, and no
     entry carries a retry state — counts one in `topgun_write_behind_flush_refusals_total`, and
     starts a store-wide hold, or renews the one in force, of `min(B << k, K)`, `k` = the commits
     refused in a row before this one, counted from the return of the refused call: 500, 1000,
     2000, 4000, 5000, 5000 … ms. The count saturates, so the length stays at `K`. Until the
     hold's time has passed no pass takes anything from a queue or calls the store, whoever woke
     it. The first pass after it is an ordinary pass over everything that is due: accepted, the
     hold ends and the count resets, so the next refusal holds for `B` again; refused, the hold is
     renewed, longer. An entry whose value cannot be encoded is not a refusal: the pass puts every
     entry it took back and the store stops the node (`TG-WB-010`, `site="encode"`).
  4. **The shutdown drain continues the hold.** A hold in force when `hard_flush` joins the flush
     task is honoured: no drain commit starts before it ends. A drain commit the store refuses
     with an error not classified `StoreBroken` puts its entries back and renews the hold by the
     same rule, `k` continuing the flush task's count, and the drain commits them again once it
     ends. No commit starts at or after the drain deadline, and a drain whose hold ends at or
     after it stops there; every entry not stored is abandoned, never resolved, so on a WAL-backed
     store its frames replay at the next start. A broken store follows `TG-WB-010`.
  5. **Bounds that follow.** Notation: `m = min(L, ⌊8 MiB / v_max⌋) ≥ 1`, the fewest entries a
     pass takes when that many are due, for encoded values of at most `v_max` bytes; `C_pass` =
     the longest pass, one commit and its selection and settle. Hold time is excluded from every
     pass count below.
     - *A store that refuses every call — the exact count.* With the defaults and calls that
       return at once, the flush task calls it at 0, 0.5, 1.5, 3.5 and 7.5 s and then every 5 s
       (12.5, …, 57.5 s): **15** calls in `[0, 60 s)`, with 10 and with 1000 entries buffered. A
       call that takes time, and the wake-up of the loop on the interval, shift the later calls
       later, which only lowers the count.
     - *The same store — the loose bound.* At most `1 + ⌈log₂(K/B)⌉ + ⌈D/K⌉` calls in any
       stretch `D` that begins with a refusal and contains no accepted call — 17 for `D = 60 s`.
       A bound, not a count.
     - *Any pattern of answers.* Every refused call is followed by at least `B` with no call,
       whatever the store accepted before, so at most `1 + D/B` refused calls fall in any stretch
       `D` — also for a store that flaps, and across the flush → drain boundary. A hold that
       begins after an accepted call starts at `B`.
     - *When the store returns at `T`, with no write after `T`:* every entry buffered at `T` is in
       a pass that begins no later than `T + K + I + ⌈N_T / m⌉ · C_pass`, `N_T` = entries
       buffered at `T` — `T + 5100 ms + C_pass` while they fit in one pass. `C_pass` itself is
       **not bounded** by this store.
     - *A new key `H` due at `t0`, outside a hold,* is in one of the first `⌈(Q + 1) / m⌉` passes
       that begin after `t0`, `Q` = due entries ahead of it in `(store_time, sequence)` at `t0` —
       within `⌈(Q + 1) / m⌉ · (C_pass + I)`. `store_time` affects only this **order**:
       production passes the wall clock, which can step back, and after a backward step a later
       write can sort ahead of `H` and count in `Q`. During a hold `H` waits for the hold's end,
       at most `K` after the last refused call, and the bound applies from the first pass after
       it.
     - *The drain against a store that refuses every commit* makes at most
       `1 + ⌈log₂(K/B)⌉ + ⌈T_drain / K⌉` commits, `T_drain` its deadline — a bound, not a count.
     - *Order.* Entries of one partition may be stored out of their WAL order; the WAL watermark
       and the flushed watermark stay at or below the lowest unresolved sequence. When the store
       accepts a key again, the last value it receives for the key is the key's newest buffered
       value, and it receives no older value of the key after a newer one.
- **The known cost.** A refused commit keeps every entry it carried pending, so the node-wide
  flushed watermark stops behind the lowest of them and no tombstone is pruned on any map of the
  node until the store accepts a pass again. This is correct: the fence must not pass a tombstone
  the store did not get. The fence stays node-wide: during an outage a per-partition or per-map
  fence would release only partitions with nothing pending, and a prune there writes into the
  same refusing store. How long and how far it is held:
  `topgun_write_behind_oldest_refusal_age_seconds` (the time since the first refused commit of the
  hold in force: pruning has stood still for at least this long, and may have stopped earlier,
  at the write of the oldest pending entry), and, published unless `TOPGUN_PRUNE_RECORD` is a
  falsey word, `topgun_or_prune_conjunct_durable_watermark_lag` (epochs),
  `topgun_or_prune_conjunct_retained_epochs_durability_only` and
  `topgun_or_prune_conjunct_retained_refs_durability_only` (what only this fence retains), and
  `topgun_or_prune_durable_epoch_watermark` beside `topgun_or_prune_current_epoch`.
- **Maintaining code:** `write_behind.rs` — `due_deadline` (no store-time deadline at
  `write_delay_ms = 0`), `run_flush_pass`, `select_pass` (the selection and the pass limits),
  `encode_put`, `commit_prepared` (rows planned per commit), `settle_batch`, `put_back`,
  `settle_stored`, `hold_after_refusal`, `end_hold`, `publish_hold`, `retry_backoff`,
  `RetrySchedule`, `HoldState`, `flush_loop` (the next pass at once only after a cut pass),
  `PassSelection::cut`, `report_retries`, `report_hold`, `drain_for_shutdown`, `drain_pass`,
  `commit_drain_batch`; `PartitionQueue::take`, `PartitionQueue::retire_into_queued`;
  `DelayedEntry::pass_order`, `inherit_from`.
- **Enforcing test:** `write_behind.rs::a_refused_commit_starts_a_hold_after_one_call`,
  `write_behind.rs::a_refused_single_entry_commit_starts_a_hold`,
  `write_behind.rs::the_pass_after_a_hold_stores_everything_due_in_one_call`,
  `write_behind.rs::a_store_that_refuses_everything_gets_fifteen_calls_a_minute`,
  `write_behind.rs::refused_calls_are_at_least_the_base_apart_whatever_the_store_does`,
  `write_behind.rs::the_refusal_series_follow_the_hold`,
  `write_behind.rs::the_drain_retries_a_refused_commit_until_its_deadline`,
  `write_behind.rs::a_refused_tombstone_holds_the_fence_until_the_store_takes_it`,
  `write_behind.rs::an_entry_refused_for_longer_than_the_old_ladder_is_stored_when_the_store_returns`,
  `write_behind.rs::a_hold_makes_no_store_call_even_when_a_flush_is_requested`,
  `write_behind.rs::after_a_refusal_longer_than_the_old_ladder_the_buffer_drains_within_one_backoff_cap_and_one_interval`,
  `write_behind.rs::a_refused_cell_entry_persists_what_the_cell_holds_when_it_is_accepted`,
  `write_behind.rs::a_store_that_refuses_slowly_is_called_once_at_a_time_and_left_alone_for_a_hold`,
  `write_behind.rs::entries_put_back_by_a_hold_are_accounted_like_a_retry`,
  `write_behind.rs::a_refused_pass_count_at_its_maximum_holds_for_the_cap_and_the_flush_task_lives`,
  the tests of `write_behind_batch_tests.rs` over a counting engine on redb (redb: no
  `unsynced_write_survives_process_crash`, so its pass commits are durable):
  `b01_a_pass_is_one_durable_engine_write_holding_its_entries_and_rows`,
  `b02_a_pass_takes_at_most_1000_entries_or_8_mib_and_the_first_entry_whole`,
  `b03_passes_run_back_to_back_while_entries_are_due`,
  `b05_a_store_that_refuses_every_commit_starts_a_hold_after_one_call`,
  `b07_the_pass_byte_limit_counts_encoded_bytes`,
  `b08_a_broken_store_in_a_pass_resolves_nothing_and_calls_no_more`,
  `b09_the_shutdown_drain_commits_in_passes_with_rows_and_stops_at_its_deadline`,
  `b10_a_refused_commit_leaves_staging_counts_and_both_watermarks_unchanged`,
  `b11_after_the_store_returns_every_buffered_entry_is_attempted_within_the_formula`,
  `b12_no_pass_commit_is_non_durable`,
  `b18_a_new_healthy_key_waits_at_most_its_queue_position_in_passes`,
  `b19_a_run_of_passes_yields_and_stops_at_the_shutdown_signal` and
  `b20_a_key_commits_in_wal_order_across_passes_and_a_coalesced_survivor_stores_its_own_wal_sequence`,
  and in `write_behind.rs` the tests of the defaults and the head age:
  `default_config_stores_a_write_within_two_flush_intervals`,
  `a_write_ahead_of_the_wall_clock_is_due_at_once`,
  `a_pass_cut_by_the_byte_cap_runs_on`,
  `a_pass_cut_by_the_entry_cap_runs_on`,
  `an_uncut_pass_waits_for_the_interval`,
  `oldest_entry_age_counts_a_refused_entry`,
  `oldest_entry_age_ignores_a_store_time_ahead_of_the_clock`,
  `oldest_entry_age_moves_during_a_hold`,
  `the_report_walks_the_queues_at_most_once_a_second`,
  `an_emptied_buffer_is_reported_at_once` and
  `a_hold_that_ends_and_begins_again_between_reports_is_walked`. All run in CI (`cargo test`).
  Which test holds which clause: the hold after one refused commit,
  `a_refused_commit_starts_a_hold_after_one_call`, `a_refused_single_entry_commit_starts_a_hold`
  and b05; the ordinary pass after a hold, `the_pass_after_a_hold_stores_everything_due_in_one_call`;
  the exact count, `a_store_that_refuses_everything_gets_fifteen_calls_a_minute`; the spacing of
  refused calls under any pattern of answers, the drain included,
  `refused_calls_are_at_least_the_base_apart_whatever_the_store_does` (a proptest, 256 cases,
  paused clock); the drain, `the_drain_retries_a_refused_commit_until_its_deadline` (refused
  twice then accepted: three commits, 500 and 1000 ms apart, the applied watermark below the
  refused entries after each refusal; refused until a 10 s deadline: commits at 0, 0.5, 1.5, 3.5
  and 7.5 s, nothing stored, every frame unapplied) and b09; the store that returns, b11; a new
  key, b18; the fence, `a_refused_tombstone_holds_the_fence_until_the_store_takes_it`; the
  refusal series and the warning, `the_refusal_series_follow_the_hold`. At process level, over
  RocksDB with an injected refusal: `tests/integration-rust/store-refusal-liveness.test.ts` — the
  retry warning carries `hold=true` and `refused_passes`, `/metrics` shows
  `topgun_write_behind_store_hold 1` and a refusal age above 0 and no retrying series, the
  refused write stays readable, both gauges read 0 once the store accepts again, and the write is
  read back from a second process after a SIGTERM during the refusal. That file is local only
  (`pnpm test:integration-rust:liveness`), for the reason given under `TG-WB-004`; a CI job that
  runs it is TODO-832. The two bounds labelled "a bound, not a count" are derived by reading
  `hold_after_refusal` and `retry_backoff`; no test asserts them as written.
- **Violation consequence:** an acknowledged write is lost on a running node. When the flush
  gave up on a refused entry, the entry's staging slot went with it, and a read of the key was
  then answered from the inner store, which never got the write: after an eviction an LWW write
  read as the previous value or as no record, a removed record came back at once, an OR add
  lost its tag and an OR remove its tombstone — and the next write of the key was built on that
  stale value and stored that way. Only a restart, replaying the WAL, brought the write back.
- **Discovered by:** a review of what a read returns after the flush gave up on an entry; fixed
  and catalogued by SPEC-390; restated for batched passes by SPEC-395b; restated for one
  store-wide hold per refused commit by SPEC-430b.
- **Status:** decided, **enforced** — within the limits listed under "Not claimed" below.

**Not claimed.**

- **A store that never returns.** The entries stay buffered, the buffer fills and writes of new
  keys are refused at the capacity, the WAL grows and tombstone pruning stops, for as long as it
  lasts. That is the back-pressure, not a defect; how far the WAL grows is not measured or
  limited (TODO-757).
- **A store that refuses one write for good.** A store's `commit` that returns an error not
  classified `StoreBroken` for one particular write is outside the commit contract
  (`TG-WB-012`): the store's own refusals of a record are refused at admission or stop the node.
  Such a refusal would look like an outage — a hold, the stall alarm, the buffer bound — and
  would not be isolated: it holds the whole node until a restart, where WAL recovery halves the
  refused part down to the one frame, holds it (`TG-WAL-015`), and stores the rest. A restart is
  the operator's remedy.
- **`TOPGUN_WRITEBEHIND_CAPACITY=0` with a store that refuses** is not supported: nothing then
  bounds the buffer, and memory grows for as long as the store refuses.
- **A store call that does not return.** Calls of the flush task do not overlap and each hold
  is counted from the return of the refused call. No timeout is put around a flush commit: a call
  that never returns stops the flush task for as long as it hangs (TODO-1039). The commit runs
  synchronously on the runtime worker (TODO-865). A drain commit that has started is not cut on
  the engine store, so a stop may overrun its deadline by one commit.
- **A frame the store refuses at boot.** WAL recovery logs the refusal and continues; the frame
  is not handed to this schedule and is not retried until the next restart (TODO-823).
- **How many times the store is called for one key.** A key written again while its entry is
  held by a pass is stored twice when the held entry is accepted, and an entry is in every
  refused commit of its pass. The statement gives the order, not the count.
- **The stall alarm during an outage.** Once a partition's stall has outlasted
  `TOPGUN_WAL_WATERMARK_STALL_BOUND_MS`, the watchdog reports it at `ERROR` on every tick for
  every partition with a pending entry and ongoing writes, for the rest of the outage. It is
  not rate-limited (TODO-757).
- **Two writers of one key.** Outside the precondition. A caller that writes the write-behind
  store directly — `DeviceIdentityStore` — is outside `TG-KEY-001` and has to exclude a second
  writer of its key itself.
- **The inner stores of the tests.** The tests in `write_behind.rs` use a test double as the
  inner store; the batch tests use redb through a counting engine that injects the refusals; the
  process-level test uses RocksDB with an injected refusal.
- **The crash harness.** Its model still describes a flush that gives up; its proofs of
  recovery after a crash are proofs about that model and are not evidence for this schedule
  (TODO-829).
- **Simulation.** A simulation cluster node has no write-behind store and no store fault, so no
  simulation test exercises this row (TODO-830).
- **Performance.** Not measured here; the measurement of the batched pass is SPEC-395c R5.
- **The client.** Nothing is sent to a client about a refused entry.

### TG-WB-010: A write-behind store whose inner store reports itself broken fails like a store whose background task panicked: new writes are refused, nothing it holds is resolved, and the server binary exits 72

- **Scope:** `WriteBehindDataStore` — the refusal branch of its flush task (a pass commit, and
  a pass that meets a value it cannot encode) and of its shutdown drain, its failure record and lifecycle state, `hard_flush`;
  `MapDataStore::classify_error` and its one override, `EngineMapDataStore::classify_error`
  (the server's store, `RocksDataStore`, is `EngineMapDataStore` over `RocksKvEngine`; the redb
  store, `RedbDataStore`, kept as the source of the one-time engine migration, is
  `EngineMapDataStore` over `RedbKvEngine`); and the
  shutdown path of the server binary (`bin/topgun_server.rs`). The store half holds for any
  embedder; the exit code is a property of the server binary only.
- **Statement:**
  1. **Classification is by type.** An inner-store error is classified by
     `MapDataStore::classify_error`, whose default answer is `Unknown`. Only the engine store
     overrides it (its engine maps the engine's error to `KvError::Broken { cause }`, and the
     store's `classify_error` reads that variant). **RocksDB** (`rocks_engine.rs::broken_cause`,
     an exhaustive `match` over the binding's `ErrorKind` without a wildcard arm, so a new
     upstream kind breaks the build): `IOError` is `Io(Other)` — the binding exposes no
     subcode, so a full disk is not told apart from another I/O error — and `Corruption` is
     `Corrupted`; after either, RocksDB itself refuses further writes on the handle. Every other
     kind (`NotFound`, `NotSupported`, `InvalidArgument`, `MergeInProgress`, `Incomplete`,
     `ShutdownInProgress`, `TimedOut`, `Aborted`, `Busy`, `Expired`, `TryAgain`,
     `CompactionTooLarge`, `ColumnFamilyDropped`, `Unknown`) is `Unknown`; `PreviousIo` and
     `LockPoisoned` are never produced on RocksDB, which re-reports its background error with
     the original kind. The error text is never read. **redb**: it returns `StoreBroken(cause)` for a
     `redb::StorageError` — bare, or inside
     `CommitError::Storage`, `TransactionError::Storage` or `TableError::Storage` — that is one
     of four causes: `Io` (with the `io::ErrorKind`, so a full disk shows as `StorageFull`),
     `PreviousIo` (the handle has latched after an earlier I/O error), `Corrupted` and
     `LockPoisoned`. The answer is decided from the error's type, never from its message. Every
     other error — `ValueTooLarge`, `TableTypeMismatch`, the map-name refusal, any non-redb error
     — is `Unknown`. `StoreBroken` means an error the store treats as fatal for this process; it
     is not a proof that no later call could succeed (see "Not claimed"). **The store's own
     inconsistency** is a fifth cause, `Inconsistent`, the same on every engine: the engine
     store's `commit` returns a `StoreInconsistent` error when it meets a row it wrote itself in a
     state it never writes — a record version row that does not decode, a version regression, a
     registry row that does not decode, a put whose map has no registry row after its plan, a
     next-map-id row that does not decode, an applied watermark of a partition out of range or
     below the one the store holds — and when its engine refuses an argument of the batch it
     built (`KvError::InvalidArgument`: an entry above RocksDB's size limit, `TG-WB-012`), naming
     the map and key wherever the site knows them. `EngineMapDataStore::classify_error` answers
     `StoreBroken(cause)` when the first `KvError` of the chain is `Broken { cause }`, else
     `StoreBroken(Inconsistent)` when a `StoreInconsistent` is anywhere in the chain, else
     `Unknown`. A map name the store refuses and an exhausted map-id space are `Unknown`: both are
     refused at write-behind admission (`TG-WB-012`), so a commit meets them only for a write no
     admission checked (WAL recovery, a direct inner-store write).
  2. **The reaction is the failed state of `TG-WB-006`.** When an inner-store call of the flush
     task or of the shutdown drain returns an error classified `StoreBroken`, the store, in one
     synchronous stretch with no await, records the failure (cause `StoreBroken`, task `Flush`),
     enters the failed state, logs one error line and counts it. From then on `add`, `remove`
     and `remove_all` return an error before a WAL sequence is assigned and before anything is
     appended to the WAL, and `hard_flush` returns an error whose source is the recorded
     failure, whatever started the stop.
  3. **Nothing it holds is resolved.** On a `StoreBroken` commit every entry of the pass not
     stored goes back to its queue **untouched**: a broken store says nothing about a record, so
     no entry is singled out. The error line names the record a `StoreInconsistent` in the error's chain names,
     else the first entry of the failing commit, and its `error` field is the whole chain. The
     drain abandons
     every entry it has not stored; their WAL sequences are abandoned, never resolved. On a
     WAL-backed store every acknowledged write the store did not take stays in the unapplied
     window and is replayed at the next start.
  4. **The flush task stops calling the store.** After the failure no later pass makes an inner
     call; the flush task still exits on the shutdown signal. The shutdown drain calls the store
     at most once more: it stops at its first `StoreBroken` refusal.
  5. **Once per process.** A second `StoreBroken` classification — the drain after the flush
     task — adds no line and no count. **The first recorded failure wins:** the record is set
     only if empty, so a broken store followed by a watchdog panic exits 72 (with the panic line
     also in the log), and a panic followed by a broken store exits 70 (with the store-broken
     line and count also there).
  6. **The server binary exits 72.** It reports not ready, runs the shutdown of `TG-WB-006`, and
     ends with exit code 72 when that shutdown completed, 71 when it panicked or passed its
     deadline. The kind is read from the recorded failure after `hard_flush` returned, so a stop
     begun by a signal on a broken store also exits 72.
  7. **`Unknown` follows `TG-WB-009`.** An error classified `Unknown` is handled by
     `TG-WB-009`: in the flush task the one refused commit starts a store-wide hold, and the first
     pass after it is an ordinary pass over everything due; in the shutdown drain a refused commit
     is retried on the same hold lengths until the drain deadline. A value the flush task cannot
     encode is not `Unknown`: the pass puts every entry it took back, makes no store call, and
     records cause `inconsistent` with `site="encode"`, naming the entry's map and key, so the
     node stops as for a broken store.
  8. **Recovery holds an inconsistent frame.** WAL recovery (`TG-WAL-015`) ends the replay of a
     partition on `StoreBroken` with cause `io`, `previous_io`, `corrupted` or `lock_poisoned`.
     `StoreBroken(Inconsistent)` concerns the frame's own rows, so recovery treats it as any other
     refusal: the part is halved down to single frames, the frame refused alone is held and logged
     with `cause="inconsistent"`, and the replay of the partition goes on past it. The asymmetry
     is deliberate: at runtime the same error stops the node (exit 72); at boot one bad frame
     neither crash-loops the start nor stops the replay of every later frame of its partition.
- **Mechanical predicate:** on a write-behind store over an engine store whose engine has
  returned an error it classifies broken (a `RedbDataStore` whose backend returned an I/O error;
  a RocksDB engine whose directory was made read-only): (a) once the flush task's call that returned the error has returned,
  the next `add`, `remove`, `remove_all` returns the store-broken sentence and the WAL saw no
  append for it; (b) `background_failure()` holds `Some` with `store_broken() == true`; (c) the
  flush task makes no further inner call; (d) `hard_flush` calls the store at most once and
  returns `Err`; (e) every WAL frame of every entry it did not store is still in
  `wal.unapplied(p)`; (f) `exit_code_for(StoreBroken, Completed) == 72`; (g) a store reopened
  over the same bytes with the backend healed, after `WalRecovery`, holds every acknowledged
  value.
- **Maintaining code:** `map_data_store.rs` — `StoreErrorClass`, `StoreBrokenCause`,
  `MapDataStore::classify_error`. `rocks_engine.rs` — `broken_cause` and `kv_error`, the one
  conversion of a RocksDB error at the boundary. `redb.rs` — `broken_cause`, the `fault_io` backend
  (`fault-injection` builds and tests only). `redb_engine.rs` — the error mapping
  (`kv_from_storage`, `kv_from_commit`, `kv_from_transaction`, `kv_from_table`) that turns the
  four causes into `KvError::Broken`. `engine_store.rs` — `classify_error`, the
  `StoreInconsistent` sites of `commit` and `write_ops` (`check_version_regression`,
  `registry_row`, `planned_id`, `stored_next_map_id`, the applied-watermark checks, the
  `InvalidArgument` arm of `commit`), and the registry-read rule: a registry read that fails is an error, never "no such map", so a remove
  is not reported done on a broken store. `write_behind.rs` — `run_flush_pass` (a
  `StoreBroken` commit, and a value that cannot be encoded, put every entry of the pass back with
  `put_back`, untouched), `flush_loop` (a broken store ends the run of passes for good)
  and the `store_broken` flag of `RetrySchedule`, `record_store_broken` (record, state, line, counter in that order),
  `failed_reason`, the refusal arm of `drain_for_shutdown`, `finish_shutdown`,
  `BackgroundFailure::{store_broken, cause_label}`. `wal/mod.rs` — `commit_batch`, which ends a
  partition's replay on every `StoreBroken` cause but `Inconsistent`, and `log_unreplayed`'s
  `cause` field. `bin/topgun_server.rs` — `exit_code_for`, `FailureKind`,
  `failure_kind_after_drain`, `log_store_failure`.
- **Enforcing test:** `redb.rs::a_latched_redb_store_fails_the_write_behind_store` — over a
  redb store whose backend returned ENOSPC once, the next write is refused, the failure is
  recorded and `hard_flush` returns an error; `rocks_engine.rs::r_a_real_io_error_is_broken_io`,
  `r_a_real_corruption_is_broken_corrupted`, `r_a_broken_cause_covers_every_kind` — RocksDB's
  classification over real faults. They run in CI (`cargo test`). The table below lists the
  others and what each one covers.
- **Violation consequence:** a node whose store handle has latched acknowledges writes (their
  frames are in the WAL) and stores none of them, retries each for the life of the process,
  holds the node-wide tombstone fence and fills its buffer until writes of new keys are refused
  — until something restarts the process, which nothing does. On a stop it reports a clean exit
  0. An acknowledged remove could be reported stored when the catalog could not be read, so its
  frame was resolved without the delete being stored.
- **Visible to an operator:** one error line per process,
  `write-behind store: the durable store is broken and stores nothing more in this process; writes are refused from now on and the node stops`,
  with fields `cause`, `io_kind` (for `io` only), `error`, `map`, `key` and `site`
  (`flush` | `encode` | `shutdown_drain`); when the drain stops, one line
  `write-behind shutdown drain stopped at a broken store: the entries it did not store stay un-resolved and replay from the WAL at the next start`
  with `abandoned_entries` and `cause`; the binary's line
  `the durable store is broken; shutting the node down` with `cause` and `exit_code`; the
  counter `topgun_write_behind_store_broken_total{cause}` (`io`, `previous_io`, `corrupted`,
  `lock_poisoned`, `inconsistent`, each rendered at 0 from the first scrape; on RocksDB only `io`,
  `corrupted` and `inconsistent` move, and `io_kind` is always `Other`); a refused write's sentence
  `write-behind store has failed (the durable store is broken); write rejected for …`;
  `/health/ready` and `/healthz` at 503 while the stop runs; exit code 72.
- **Discovered by:** a review of what the retry-until-stored schedule of `TG-WB-009` does on a
  redb handle that refuses every call after its first I/O error; fixed and catalogued by
  SPEC-391.
- **Status:** decided, **enforced** — within the limits listed under "Not claimed" below.

| Enforcer | What it covers | Where it runs |
|----------|----------------|---------------|
| `a_latched_redb_store_fails_the_write_behind_store` (`redb.rs`) | predicate (a), (b) and (d)'s `Err`, over redb with ENOSPC injected below it: after the refused flush the next write is refused, the record holds a failure, `hard_flush` returns `Err` | CI (`cargo test`) |
| `a_shutdown_drain_on_a_latched_redb_store_reports_a_failure` (`redb.rs`) | the drain alone meets the broken store: `hard_flush` returns `Err` and the failure is recorded, so a stop begun by a signal is a failure | CI (`cargo test`) |
| `a_remove_on_a_store_that_cannot_read_its_catalog_is_not_reported_done`, `a_remove_all_on_a_store_that_cannot_read_its_catalog_is_not_reported_done` (`redb.rs`) | a registry read that fails is an error on both remove paths, not "no such map, nothing to delete" (the test names keep the word "catalog" of the table-per-map store) | CI (`cargo test`) |
| `t_classify_by_type` (`redb.rs`) | each of the four causes in each wrapper, also under `.context(..)`, is `StoreBroken` with its cause; `ValueTooLarge`, the map-name refusal, a real `TableTypeMismatch`, the fault-injection refusal string and a bare `std::io::Error` are `Unknown` | CI (`cargo test`) |
| `t_previous_io_through_the_write_behind_flush` (`redb.rs`) | a handle that latched before the write-behind store saw it: the first flush meets `PreviousIo` through `TransactionError` and the store fails with cause `previous_io` | CI (`cargo test`) |
| `t_restart_heals` (`redb.rs`) | predicate (e) and (g): on a real WAL the un-stored frames stay unapplied; reopened over the same bytes with the backend healed and recovered from the WAL, every acknowledged value is there and a removed key is absent | CI (`cargo test`) |
| `the_sentinel_backend_refuses_writes_while_the_file_exists` (`redb.rs`) | the fault backend the process-level test uses: a commit passes without the sentinel file and fails with ENOSPC (`os error 28`) while it exists | CI (`cargo test`) |
| `t_no_more_calls_after_a_broken_store` (`write_behind.rs`) | predicate (c): one pass makes one inner call; every entry is back untouched, none lost; two more passes make no call | CI (`cargo test`) |
| `b08_a_broken_store_in_a_pass_resolves_nothing_and_calls_no_more` (`write_behind_batch_tests.rs`) | after `Broken` the flush task starts no pass and makes no inner call, with entries still due, and the test ends | CI (`cargo test`) |
| `t_drain_one_call_on_a_broken_store` (`write_behind.rs`) | predicate (d) and (e) for the drain: one inner call, `Err` with a store-broken source, every entry's frames abandoned and none resolved, the drain line with `abandoned_entries` | CI (`cargo test`) |
| `t_unknown_unchanged` (`write_behind.rs`) | an `Unknown` refusal: a hold after the one refused commit with every entry back untouched; the drain honours the hold, which ends past its deadline, so it makes no call and abandons the four; no record, `hard_flush` `Ok` | CI (`cargo test`) |
| `an_unencodable_entry_fails_the_store_as_inconsistent` (`write_behind.rs`) | statement 7's unencodable value: the store fails with cause `inconsistent`, `site="encode"` and the entry's map and key; every entry of the pass, the unencodable one included, is still buffered with its WAL sequences pending, the buffered counts unchanged, the flushed watermark not past them; no further inner call | CI (`cargo test`) |
| `t_once_per_process` (`write_behind.rs`) | broken in a pass, then again in the drain: one line, count 1 | CI (`cargo test`) |
| `t_metric_broken` (`write_behind.rs`) | the four series at 0 after construction; the failure's cause at 1; the panic counter unchanged | CI (`cargo test`) |
| `t_refuse_broken` (`write_behind.rs`) | each write entry returns the store-broken sentence, the WAL saw no append, the pending count is unchanged | CI (`cargo test`) |
| `t_read_after_break` (`write_behind.rs`) | after the failure a read of an acknowledged key answers its value from the slot, with no inner call | CI (`cargo test`) |
| `a_panicked_store_shutdown_keeps_its_context_text` (`write_behind.rs`) | the panic texts of `TG-WB-006` are not changed by the new cause: `hard_flush`'s context after a panic stays byte for byte | CI (`cargo test`) |
| `bin_broken_exit_code_for_is_total`, `bin_broken_signal_then_a_broken_store_in_the_record_exits_72` (`bin/topgun_server.rs`) | predicate (f): `exit_code_for` over every kind and shutdown outcome; on the signal path a store-broken record read after `hard_flush` gives 72, a panicked one 70 | CI (`cargo test`) |
| `r_a_broken_cause_covers_every_kind` (`rocks_engine.rs`) | the table over all 16 `ErrorKind`s of the binding: `IOError` → `Io(Other)`, `Corruption` → `Corrupted`, the other 14 → not broken | CI (`cargo test`) |
| `r_a_real_io_error_is_broken_io` (`rocks_engine.rs`) | a real `IOError`: an engine with small memtables in a directory made read-only (`0555`) is written until a memtable switch must create a file; the binding's `kind()` is `IOError`, the engine answers `Broken { cause: Io(Other) }`, and the next write again; fails, not skips, when run as root | CI (`cargo test`) |
| `r_a_real_corruption_is_broken_corrupted` (`rocks_engine.rs`) | a real `Corruption`: bytes of a flushed table file's data block flipped, the engine reopened, a read answers `Broken { cause: Corrupted }`; the binding's `kind()` is asserted too | CI (`cargo test`) |
| `the_stores_own_consistency_refusals_are_inconsistent` (`engine_store_tests.rs`) | statement 1's fifth cause, one arm per site: a malformed version row, a version regression, an applied regression, a partition out of range, a malformed registry row, no registry row after the plan, a malformed next map id are `StoreBroken(Inconsistent)`; a refused name and an exhausted id space at the commit are `Unknown` | CI (`cargo test`) |
| `an_oversized_put_at_commit_is_inconsistent` (`engine_store_tests.rs`) | an engine `InvalidArgument` at the commit (RocksDB with lowered entry limits): `StoreBroken(Inconsistent)`, the largest put named, the engine's error kept in the chain, nothing of the batch written | CI (`cargo test`) |
| `a_store_inconsistency_stops_the_node_like_a_broken_store`, `the_store_broken_line_names_the_failing_record_and_the_whole_chain` (`write_behind.rs`) | over the bare engine store, a flush commit meeting a malformed version row of `k2` behind first entry `k1`: the `inconsistent` series at 0 before, 1 after; the next write refused, `hard_flush` `Err`, the frames unapplied; the line names `k2` and carries the whole chain | CI (`cargo test`) |
| `recovery_holds_an_inconsistent_frame_and_replays_the_rest_of_its_partition` (`store_mode_tests.rs`) | statement 8: a frame refused as `StoreInconsistent` among five is held with `cause="inconsistent"`, the four others replayed, no broken-store line | CI (`cargo test`) |
| `tests/integration-rust/store-broken.test.ts` | the CONSEQUENCE at process level on the release binary over RocksDB, a client connection open throughout: `engine.rocksdb` made read-only under the running server, so RocksDB meets a real I/O error when it must create a file; the process exits 72 by itself with `cause="io"` and the three lines, `/health/ready` never answers 200 again; after a restart with the modes restored every acknowledged key reads back; a restart while the directory is still read-only exits 1 at the store open, names the permission error and leaves the WAL directory as it was, and a third start reads every key back | the default `pnpm test:integration-rust` run |

**Not claimed.** Each of these is outside the statement, or is in it and rests on something
weaker than a test.

- **The read path.** `load`, `load_slot`, `load_all`, scans and `list_maps` of an uncached page
  on a latched handle return the error to their caller, per request; they do not fail the node.
  A latched node that receives no write is not stopped until a write reaches the flush
  (TODO-838).
- **The backup pass-throughs** `add_backup` / `remove_backup` return the error to their caller
  and are not classified.
- **Boot recovery.** A store-broken refusal during WAL replay is logged and the boot continues;
  the node starts on a latched handle and stops at its first flush (TODO-823).
- **A crash loop** on a corrupted file or a still-full disk is not detected or delayed by the
  process; the supervisor paces it. On a still-full disk it is a loop of exit 1 at the store
  open.
- **One corrupted page stops the node**, although redb raises `Corrupted` per page (and RocksDB
  per block) and the other pages still read. Likewise a `LockPoisoned` that came from a per-transaction lock after a
  caught panic stops it. The class is "fatal for this process" by decision, not a proof that no
  later call could succeed.
- **A full disk is not shown.** On redb ENOSPC comes from a wrapper below redb; on RocksDB the
  fault is a real read-only directory, not a full one, and `io_kind` is `Other`, so a full disk
  is not told apart from another I/O error. No run used a real full filesystem. In particular
  exit 134 — a WAL write or fsync aborting the process on a really full disk shared by the WAL
  (`TG-WAL-007`) — is not shown: neither fault reaches the WAL.
- **A store that fails at its open** (a corrupted RocksDB store, a directory the open cannot
  write) is refused with exit 1 at every start (`store engine: cannot open …`), not 72; 72 is a
  runtime contract of a store that has acknowledged writes in this process.
- **`io_kind`** is visible on the first error only; a `PreviousIo` record has none.
- **The metric** may not be scraped before the process exits.
- **The per-entry drain `warn!` lines** for abandoned entries are still one per entry, so a
  large buffer logs one line per entry; on a broken store each names the broken store and its
  `cause` instead of a timeout.
- **A refused map name and an exhausted map-id space at a commit** are `Unknown` and follow
  `TG-WB-009`; they reach a commit only for a write no admission checked (WAL recovery isolates
  and holds such a frame, `TG-WAL-015`; a direct inner-store write returns the error to its
  caller). redb's `ValueTooLarge` and `TableTypeMismatch` are `Unknown` too; redb is only the
  source of the one-time engine migration.
- **An unencodable value crash-loops on its key.** It stops the node (exit 72,
  `cause="inconsistent"`, `site="encode"`); at the next start recovery's prepare fails to encode
  the same value and holds the frame with `cause="prepare"`, the rest of its partition replays,
  and the next write of that key stops the node again. The operator's remedy is a restore from
  backup. No such value is known: `rmp_serde` is not known to fail on a `RecordValue`. The
  shutdown drain abandons such an entry with a warning; its frame replays.
- **An inconsistency can crash-loop on its key, by cause.** `inconsistent` stops the node; what
  the next start does depends on the site. A version or registry row that does not decode is met
  first by recovery's version read (`prepare_entry`), so the frame is held with `cause="prepare"`
  and the next write of the key stops the node again. A version regression is not met at all: the
  frame's sequence is at or below the stored version, so the gate skips it as applied and the node
  runs on. Statement 8's `cause="inconsistent"` hold applies only when recovery's own commit is
  refused (a malformed next-map-id met by a new map, an applied-watermark refusal, an entry above
  RocksDB's size limit). Where a frame is held a restart does not heal the node; the operator's
  remedy is a restore from backup.
- **`inconsistent` out of process** is not shown by a process-level test; the exit code does not
  depend on the cause, and is shown for `io` by `store-broken.test.ts`.
- **A panic inside redb** (its own `.lock().unwrap()`) is the `TG-WB-006` path, not this one.
- **RocksDB's classification is the binding's.** `kind()` comes from `rust-rocksdb`'s mapping of
  RocksDB's status code; the two real-fault tests above assert it on the raw error, so a binding upgrade that
  changes the mapping fails there.
- **The window.** A write that loaded the lifecycle state before the record was made is
  acknowledged: its frame is in the WAL; the drain abandons it; it replays.
- **A store without a WAL** (`WriteBehindDataStore::new`): abandoned entries are lost at the
  exit, as under `TG-WB-006`.
- **A latched handle with nothing queued at SIGTERM exits 0.** The drain makes no store call, so
  it never meets the latch; the node stops clean and the next start opens a fresh handle.
  Consistent with the read path being out (TODO-838).
- **The order "record before state"** inside `record_store_broken` is pinned by reading the
  code, not by a test or a mutant: no test can place a write between two synchronous
  statements of one thread.
- **The order of two failures in one process** (the first record wins) is pinned by reading;
  no test drives a broken store and a panic in the same process.

### TG-WB-011: A write that adds a key or value bytes to the write-behind buffer is refused, temporarily, while the buffer is at its key or byte bound, decided before the write changes anything; acknowledgement never waits for the store engine

- **Scope:** `WriteBehindDataStore` — `admit_write` (the one bound decision of `admit_value`,
  `admit_in_place`, `remove` and `remove_all`; `add` calls `admit_value`, `add_with_witness` decides
  no bound) — and `DefaultRecordStore`: `put`, which calls `MapDataStore::admit_value`, and
  `update_in_place`, which calls `MapDataStore::admit_in_place`, both for `Client` and `CrdtMerge`
  provenance before the first engine call, and `remove`, which reaches the data store before the
  engine.
- **Statement:** with `B = capacity_bytes > 0` (`TOPGUN_WRITEBEHIND_CAPACITY_MB`), while the
  buffered bytes are at or above `B`:
  - a plain write (`WriteSource::Value`) whose charge is above 0 is refused with `Write-behind byte
    capacity exceeded` unless its key's staging slot already carries at least that charge — a
    rewrite that does not grow, whether the key's entry is queued or held by a pass;
  - every in-place write of `Client` or `CrdtMerge` provenance is refused before the engine is
    called, so the cell, its cost, the engine slot, the WAL (no sequence assigned) and both
    counters are as before; this pre-check applies the key rule too;
  - each write is bounded exactly once, before its own mutation: a `put` of `Client` or
    `CrdtMerge` provenance by `admit_value` before the engine and the observers, an in-place write
    by `admit_in_place`, a direct `add` (cursor and credential rows) by `admit_value` before its
    queue insert, a remove and a `remove_all` by `admit_write` before theirs; the write-through of
    an admitted `put` or in-place write (`add_with_witness`) decides no bound, so it is not refused
    at a bound after its mutation;
  - a remove, a `remove_all` and an LWW write of a top-level `null` (charge 0) are never refused
    by the byte bound; the key bound is unchanged and can still refuse a remove of a key that is
    not buffered once the buffer is at its key capacity, as a write of any new key;
  - every refusal is a temporary error (the transient `internal`, 500), counted once under
    `bound="keys"` or `bound="bytes"`, the key bound checked first;
  - **the admission order:** `admit_write` decides the map name, then one record's size (both
    `TG-WB-012`, the size counted under `bound="record"`), then the key bound, then the byte
    bound; `admit_value` and `admit_in_place` ask `MapDataStore::admit_map` last, so a refusal at
    any bound leaves no promised map id behind;
  - **one bounded engine read:** acknowledgement never takes the engine store's registry lock and
    reads no engine row, except that `EngineMapDataStore::admit_map` reads a map's registry row
    once — a point read, outside its reservation mutex, changing nothing but its cache — when the
    map is not in the registry cache and the map-id space is, with the outstanding promises,
    exhausted (`TG-WB-012`); the admission is still decided before the write changes anything;
  - **a write refused at a bound leaves no trace** at the record store: a `put`, `remove` or
    in-place write of `Client` or `CrdtMerge` provenance refused at either bound leaves the engine
    (the key's value, residency, dirty flag and write token), the mutation observers (no call), the
    WAL and both counters as they were, so no read and no subscriber sees a write that was not
    acknowledged. This covers bound refusals only (see "Not claimed").
  No write call waits for the store engine: a flush commit blocked inside the store reaches
  writers only as refusals at these bounds, and once it returns both counters fall.
- **Mechanical predicate:** under a paused clock with a flush pass parked inside its commit,
  every `add` and `remove` returns without the park being released; at the bounds a new key is
  refused under `bound="keys"`, a growing plain value under `bound="bytes"`, a non-growing
  rewrite of a queued or held key and a remove of a buffered key are admitted; after the release
  both counters fall and a new key is admitted.
- **Maintaining code:** `write_behind.rs` — `admit_write`, `admit_value`, `admit_in_place`,
  `add` (admits, then `add_with_witness`, which decides no bound), `charge_of`, `stage` (the slot
  carries its write's charge); `default_record_store.rs` — `put` (`admit_value` before the engine
  and the observers, the write-through after them), `remove` (its delete staged first), and
  `admit_in_place_write`, called from `update_in_place` after `refuse_foreign_token`.
- **Enforcing test:** `write_behind.rs::a_commit_blocked_in_the_store_reaches_writers_as_bound_refusals`
  and `prefix_watermark_proptest.rs::an_in_place_write_over_the_byte_budget_is_refused_before_its_mutation`.
  Both run in CI (`cargo test`). The table below lists the others.
- **Violation consequence:** a buffer of large values, or OR slots that keep growing during a
  store outage, exhaust the process's memory before any write is refused; the process is killed
  and restarts by replaying the WAL — a crash loop, not data loss. Or, the other way: a delete or
  a non-growing rewrite refused at the budget jams a client on an op that would relieve the
  pressure.
- **Status:** decided, **enforced** — within "Not claimed" below.

| Enforcer | What it covers | Where it runs |
|----------|----------------|---------------|
| `a_commit_blocked_in_the_store_reaches_writers_as_bound_refusals` | the statement end to end with a pass parked in its commit: both bounds, both kinds of admitted writes, no write waits, counters fall after the release | CI (`cargo test`) |
| `the_byte_budget_holds_through_a_store_wide_hold` | growth refused at the budget during a store-wide hold; counters at 0 once the store accepts | CI (`cargo test`) |
| `a_value_is_refused_once_the_buffered_bytes_reach_the_budget`, `a_value_larger_than_the_whole_budget_is_admitted_into_a_buffer_below_it`, `a_rewrite_that_does_not_grow_is_admitted_over_the_budget`, `a_rewrite_that_grows_is_refused_over_the_budget` | the plain-write rule: refused at exactly `B`, admitted at `B − 1`; a value above `B` admitted below it; equal and smaller rewrites of a queued and of a held key admitted; a growing rewrite refused | CI (`cargo test`) |
| `a_remove_is_never_refused_by_the_byte_budget`, `a_null_lww_write_is_never_refused_by_the_byte_budget`, `a_zero_byte_budget_refuses_nothing` | charge-0 writes over the budget, with the key count below capacity; a top-level `null` with and without TTL charged 0, a nested `Null` charged and refused; `B = 0` | CI (`cargo test`) |
| `a_key_refusal_is_not_also_a_byte_refusal`, `capacity_refusals_are_counted_by_bound` | the key rule first, one refusal counted once, each under its own bound | CI (`cargo test`) |
| `the_byte_bound_overshoot_is_the_stated_one` | the counter reaches but does not exceed `B − 1 + W_b + H_b` with parked writers and a parked pass | CI (`cargo test`) |
| `an_in_place_write_over_the_byte_budget_is_refused_before_its_mutation`, `an_in_place_write_of_backup_provenance_is_not_pre_checked` (`prefix_watermark_proptest.rs`) | the in-place rule on a record store over the write-behind store: OR add and remove refused with the cell, cost, WAL and counters unchanged; `Backup` not pre-checked | CI (`cargo test`) |
| `an_admitted_in_place_write_is_not_byte_refused_after_its_mutation`, `an_admitted_in_place_write_is_not_key_refused_after_its_mutation` (`write_behind.rs`) | an in-place write admitted by the pre-check is acked although the budget, or the key capacity, was reached before its write-through | CI (`cargo test`) |
| `a_put_refused_at_the_byte_bound_leaves_no_trace`, `a_write_refused_at_the_key_bound_leaves_no_trace` (`prefix_watermark_proptest.rs`) | a refused write leaves no trace, with a recording observer: a growing rewrite and a new key at the byte bound; a put of a resident and of a new key, a remove and an in-place write at the key bound — engine value, residency, dirty flag and token, observer calls, last WAL sequence and both counters unchanged | CI (`cargo test`) |
| `a_write_after_the_shutdown_flag_is_refused_before_its_mutation` (`prefix_watermark_proptest.rs`) | not a bound: a put and an in-place write of a store already shutting down are refused at their admission, the engine and the last WAL sequence unchanged, and the drain persists nothing of them | CI (`cargo test`) |
| `an_admitted_put_is_not_refused_at_a_bound_by_its_write_through` (`prefix_watermark_proptest.rs`) | a put admitted below both bounds is acked, queued and framed although an observer raised both counters to their bounds between its admission and its write-through | CI (`cargo test`) |
| `a_push_diff_over_the_byte_budget_merges_up_to_the_refused_entry` (`prefix_watermark_proptest.rs`) | a client's OR push diff over the budget: the entry whose write-through reaches the budget is merged and buffered, the next is refused and it and the rest are not merged; the same push after the drain merges all | CI (`cargo test`) |

**Not claimed.**

- **In-place writes that change nothing or do not grow, at either bound.** The pre-check runs
  before the mutation, so it does not know the outcome: over the byte budget, and — for a key that
  is not buffered — at the key capacity, a duplicate OR remove, an `OR_REMOVE` of an absent key, a
  tombstone prune (also one that finds nothing to prune) and the TTL sweep's OR removals are
  refused too, as temporary errors, where without the bound they would end unchanged. A refused
  prune logs one `WARN` per tombstone ref per pass and counts in
  `topgun_or_prune_restored_write_error_total`, the series a store write error also uses; it is
  retried by a later pass, and a refused client write is retried by the client.
- **No trace after a refusal that is not a bound refusal (TODO-992).** "A write refused at a bound
  leaves no trace" covers the two bounds only. The admission of a `put` and of an in-place write
  also refuses a store that has failed or is shutting down and a map whose tenant is closed, before
  the mutation. Three refusals can still come from the write-through, after the mutation: the
  store failing or starting its shutdown, or the map's tenant being closed, between the admission
  and the write-through — another task changes either, and only a lock held across the mutation,
  which a shutdown or a tenant drop would then wait on, could exclude it — and a WAL append that
  fails (a stopped writer, a frame that cannot be written), which is known only once it is tried.
  Such a write is not acknowledged and the client resends it, but its mutation stays: the engine
  holds the new value, dirty, reads return it and subscribers, the Merkle tree and the indexes were
  given it; it has no WAL frame, so a restart before a later write of the key stores it loses
  it.
- **A client's push diff** is merged up to the first entry refused at a bound; the rest waits for the
  client's next connection, which runs its Merkle walk again — nothing is lost, the client keeps
  its records. A mid-connection re-push is TODO-981.
- **Live gauges during a blocked commit.** `topgun_write_behind_buffered_entries`,
  `topgun_write_behind_buffered_bytes` and `topgun_write_behind_oldest_entry_age_seconds` are set
  at the end of a pass, so they hold their last values while a commit is blocked inside the
  engine; only the refusal counter moves (TODO-980).
- **An engine-debt gate.** None: RocksDB's slowdown and stop reach the flush pass, and the bounds
  turn them into refusals at the drain rate. During a RocksDB slowdown the drain is capped at its
  delayed write rate; not measured.
- **Exactness of the charge.** It is a structural estimate of the stored encoding (for an LWW
  value between half and seven thirds of it), not a heap measurement.

### TG-WB-012: A write the store could refuse on its own, or drop, is refused before the acknowledgement: map names, map ids and one record's size

- **Scope:** `WriteBehindDataStore` admission — `admit_write` (shared by `admit_value`,
  `admit_in_place`, `remove` and `remove_all`), `admit_value`, `admit_in_place`, and the
  write-through `add_with_witness`; the in-place record-size guard of
  `DefaultRecordStore::update_in_place`, which reads the cap through
  `MapDataStore::max_record_charge`; `MapDataStore::admit_map` and its one override,
  `EngineMapDataStore::admit_map`, with the engine store's map-id reservation (`plan_registry`,
  `write_ops`, `drop_tenant`); and, as the backstop, `RocksKvEngine::write`.
- **Statement:**
  1. **Names.** A write of any origin whose map name violates a clause the store refuses (empty,
     ending in `__backup`, containing U+0000: `MapNameViolation::refused_by_store`) is refused by
     `admit_write` with `MapNameRefused` (`Invalid map name {map:?}: {violation}`, the name cut
     to 128 bytes), and again by the write-through before its WAL sequence is assigned. Nothing is
     appended to the WAL, no sequence is assigned, no capacity refusal is counted and no map id is
     promised. The length bound stays an ingress rule (`TG-NAME-002`): the store keeps accepting
     long names.
  2. **Map ids.** A put to a map that has no id is admitted only if an id can be promised to it.
     `admit_map` is the last step of `admit_value` and `admit_in_place`, after every bound, and is
     asked again (idempotent) at the write-through of a `WriteSource::Value` put; a remove takes
     no promise (a delete of a map without an id writes nothing), and the write-through of an
     in-place write asks nothing again, its admission having been decided in full before its
     mutation. The engine store answers `HasId` for a map in its registry cache, `Promised` for a
     name already promised, and otherwise promises the name while `issued_next + promised <
     u32::MAX`, under a reservation mutex taken without the registry lock and with no engine call
     under it. `issued_next` counts an id from the moment a plan issues it: the plan raises it
     before its engine write and nothing lowers it. Once no id is left it reads the name's
     registry row once, outside the mutex: a row found is `HasId` (and cached), none is
     `MapIdSpaceExhausted` (`map id space exhausted: no new map can be created in this store`).
     Every issuer honours the promises: `plan_registry` issues an id to a name nobody was promised
     only while `id + promised < u32::MAX`, so `DurablePolicyStore`, the backup pass-throughs and
     WAL recovery cannot take an id promised to a buffered put. A promise is released after every
     successful batch — on the locked and on the settled path — once the batch has given the name
     an id and the cache holds it; a batch that gave it none (only a delete or a version op named
     the map) keeps it; `drop_tenant` releases the tenant's names.
  3. **One record's size.** A write whose charge (the structural estimate the byte bound
     uses, key included) is above the per-record cap `C` = `MAX_RECORD_CHARGE_BYTES` = 64 MiB, or
     a write of any kind whose key is longer than that, is refused by `admit_write` with
     `RecordTooLarge` (`record too large: {charge} bytes would exceed the per-record limit of
     {max} bytes`), and again at the write-through of a `WriteSource::Value` write. The write-behind
     reports the cap it checks through `MapDataStore::max_record_charge`, so the plain and the
     in-place check (below) read one value. A refusal of either is counted in
     `topgun_write_behind_capacity_refusals_total{bound="record"}`, rendered at 0 from
     construction, and in no other series of the store; one of a pushed OR-Map entry also counts in
     `topgun_or_push_entries_refused_total{reason="record_limit"}`. One client message (at most 2 MiB) is charged at most
     about 28 MiB — the estimator charges an integer 14 bytes for its one byte on the wire —, so
     no single client value reaches the cap. An LWW value encodes below twice its charge and an
     OR slot below three times it, so an admitted record encodes below 192 MiB, far below
     RocksDB's per-entry limit and the WAL frame's `u32` length.

     **In-place writes.** An in-place write of provenance `Client` or `CrdtMerge`
     over a store that is not null — in production every such call is an OR write: an OR add, an
     OR remove, a tombstone prune, a client's push diff — is held to the same cap `C`, decided
     around its mutation, because an OR write's growth is known only once it has run. A slot whose
     cost is above `C − C/2` before the mutation is cloned; when the mutation grows it, and grows
     it past `C`, the census charges the mutation made (live entries, live tag bytes, tombstone tag
     bytes) are taken back, the clone is put back, nothing is written through, and the write is
     refused with `RecordTooLarge`: the cell, its cost metadata, the WAL, the live OR census and
     the tombstone-bytes gauge are as they were (`TG-WB-011`, `TG-OR-008`). A mutation that does
     not grow the slot — an OR remove of a tag the slot holds, a prune, a TTL removal, a duplicate
     add — is never refused, whatever the slot's size, so an oversized slot can always shrink. An
     OR remove of a tag the slot does not hold only appends a tombstone, so it grows the slot and
     is refused at the cap like an add. The refusal ends only the write of that key: a client's push
     diff leaves the entry out, sends no event for it and goes on with the next one, because it
     would be refused again at every sync. Every other store error ends the push (`TG-WB-011`). The
     margin `C/2` (32 MiB) exceeds what one client message
     adds to a slot. A slot grown past `C` from at or below the clone threshold — more than one
     message's growth in one mutation — has no clone to restore: it is admitted and logged once
     at `ERROR` (`record size: an in-place write grew {map}/{key} past the per-record cap by more
     than one message; admitted`), with statement 5 as the backstop. Every production in-place
     write applies the ops of one client message (WebSocket or HTTP, both capped at 2 MiB), so
     that arm is not reachable from ingress today and stays as a defence. `Backup`, `Replication`
     and `Load` do not write through and are not held to the cap. With
     `TOPGUN_OR_DELTA_WAL=false` every OR write frames the whole slot; under the cap that payload
     stays far below the WAL frame's `u32` length.
  4. **Order and no trace.** `admit_write` decides name, record size, key bound, byte bound
     (`TG-WB-011`); `admit_map` comes last. An in-place write is decided in another order:
     `admit_in_place` decides the name, the key's length, the key bound, the byte bound and
     `admit_map` before the mutation, and the record cap on the slot's cost after it. So an
     in-place write a bound refuses never reaches that cap and is counted once, under `keys` or
     `bytes`, and one counted under `record` for its slot passed both bounds. A refusal at any of
     them changes nothing and leaves no promise behind; to the client it is the transient
     `internal` error (500), with no new wire kind.
  5. **The engine's backstop.** `RocksKvEngine::write` checks every key (at most `u32::MAX − 8`
     bytes, RocksDB's `kMaxWriteBatchKeySize`) and every value (at most `u32::MAX` bytes) of a
     batch before it builds the batch, and refuses the whole batch with
     `KvError::InvalidArgument`; RocksDB's `WriteBatch::put` drops an oversized entry with a status
     the binding does not return, and would write the rest. The engine store's `commit` turns that
     refusal into `StoreInconsistent` naming its largest put, so on the flush path it stops the
     node (`TG-WB-010`, cause `inconsistent`) and is never silent.
- **Mechanical predicate:** a write of a refused name, a put of a new map once no id can be
  promised, a plain record charged above the cap and a remove of a key longer than it each return
  their error from `add` / `remove`, with the WAL showing no append and no sequence assigned; an
  in-place OR add that would grow a slot above `C − C/2` past `C` returns `RecordTooLarge` from
  `update_in_place` with the slot, its cost, the buffer, the census and the tombstone bytes
  unchanged; with
  `k` ids left, concurrent admissions of distinct new maps admit exactly `k`; a direct inner-store
  add of a new map is refused while the last id is promised, also while its own batch is in
  flight; an engine batch holding an entry above the limit returns `InvalidArgument` with none of
  its keys written.
- **Maintaining code:** `map_data_store.rs` — `MapDataStore::admit_map`,
  `MapDataStore::max_record_charge`, `MapAdmission`, `MapNameRefused`, `MapIdSpaceExhausted`,
  `RecordTooLarge`, `MAX_RECORD_CHARGE_BYTES`, `CAPACITY_REFUSALS_COUNTER`;
  `default_record_store.rs` — `in_place_margin`, `InPlaceGuard` (`mutate`, `settle`),
  `undo_census`, `in_place_guard` (the provenance enumeration), `update_in_place`;
  `write_behind.rs` — `admit_write`, `refuse_store_refused_name`, `refuse_oversized`,
  `admit_value`, `admit_in_place`, the write-through re-checks of `add_with_witness`, the
  `bound="record"` registration; `engine_store.rs` — `admit_map`, `issued_next`, `promised`,
  `plan_registry` (the promise check and the plan-time raise), `release_promises` (called by
  `write_ops` after the cache fill), `drop_tenant`; `rocks_engine.rs` — the size check of `write`.
- **Enforcing test:** `write_behind.rs::a_store_refused_map_name_is_refused_before_the_wal_append`,
  `engine_store_tests.rs::concurrent_admissions_never_promise_more_ids_than_are_left`,
  `default_record_store.rs::an_or_write_that_would_grow_a_slot_past_the_cap_is_refused_before_it_changes_anything`,
  `sync.rs::an_entry_over_the_record_limit_does_not_stop_the_push`,
  `sync.rs::a_push_is_cut_among_entries_over_the_record_limit` and
  `rocks_engine.rs::an_entry_above_the_engine_limit_refuses_the_whole_batch`. All run in CI
  (`cargo test`). The table below lists the others.
- **Violation consequence:** an acknowledged write the store refuses for ever — retried for the
  life of the process while it stops tombstone pruning and fills the buffer — or, for an entry
  above RocksDB's limit, dropped from its batch while the key's version row and the advanced
  applied watermark are written, so the write is lost for good and its WAL frame collected.
- **Visible to an operator:** the refusal texts above in the failed operation's error;
  `topgun_write_behind_capacity_refusals_total{bound="record"}`; an exit 72 with
  `cause="inconsistent"` should the engine's backstop fire on the flush path.
- **Discovered by:** the store-error classification of TODO-824 and the silent drop of TODO-1040;
  SPEC-430a.
- **Status:** decided, **enforced** — within the limits listed under "Not claimed" below; the
  in-place half (statement 3) by SPEC-430b.

| Enforcer | What it covers | Where it runs |
|----------|----------------|---------------|
| `a_store_refused_map_name_is_refused_before_the_wal_append` (`write_behind.rs`) | statement 1: `add`, `remove`, `remove_all`, `admit_in_place` (its own return) and a direct `add_with_witness` refuse the three names; no WAL append, nothing buffered, no capacity refusal counted; a 600-byte name admitted | CI (`cargo test`) |
| `admission_promises_at_most_the_ids_left` (`engine_store_tests.rs`) | statement 2 at two ids left: two new maps promised, a third refused, a promise idempotent, a map with an id `HasId`, a remove admitted; the commits release the promises and the mirror is `u32::MAX` | CI (`cargo test`) |
| `concurrent_admissions_never_promise_more_ids_than_are_left` (`engine_store_tests.rs`) | 64 concurrent admissions with three ids left: exactly three | CI (`cargo test`) |
| `a_tenant_drop_a_failed_commit_and_the_fast_path_leave_the_promises_exact` (`engine_store_tests.rs`) | the release: a tenant drop releases its names, a failed commit nothing, the settled path its names, a delete-only commit keeps the promise of the buffered put | CI (`cargo test`) |
| `a_direct_write_cannot_take_an_id_promised_to_a_buffered_put` (`engine_store_tests.rs`) | every issuer honours the promises, also with the direct write parked between its plan and its engine write | CI (`cargo test`) |
| `a_put_to_a_map_that_cannot_get_an_id_is_refused_before_the_ack`, `an_existing_uncached_map_stays_writable_once_the_id_space_is_exhausted` (`write_behind.rs`) | statement 2 through the write-behind over the bare engine store: the refused put reaches no WAL; an existing map whose row is not cached stays writable at `u32::MAX` | CI (`cargo test`) |
| `a_record_above_the_size_cap_is_refused_before_the_wal_append` (`write_behind.rs`) | statement 3 with a test-sized cap: the `record` series at 0 first, a value above the cap and a key longer than it refused under `bound="record"` only, with no WAL append and no sequence; a value at exactly the cap admitted | CI (`cargo test`) |
| `an_or_write_that_would_grow_a_slot_past_the_cap_is_refused_before_it_changes_anything` (`default_record_store.rs`) | statement 3 through `update_in_place` over the write-behind with a test-sized cap and mutate closures that charge the census as the production ones do: an add that would push a slot above `C − C/2` past `C` refused, `bound="record"` up by one, the slot's value and its cost unchanged, nothing more buffered, no WAL frame written (an admitted add is framed with its witness), `live_census()` and `tombstone_bytes()` as before; a remove of a tag the slot does not hold refused the same way; an add that stays at or below `C` admitted; an add that grows a slot from below the clone threshold past `C` admitted with the `ERROR` line once; a remove of a tag that oversized slot holds admitted, shrinking it | CI (`cargo test`) |
| `one_message_grows_an_or_slot_by_less_than_the_clone_margin` (`default_record_store.rs`) | the margin of statement 3: an OR entry whose value fills the largest ingress message with positive fixints, the worst charge per wire byte, is charged below `C/2` at the production cap; changing the message caps or the estimator fails it | CI (`cargo test`) |
| `an_or_slot_encodes_below_three_times_its_charge` (`write_behind.rs`), `structural_size_is_within_the_fidelity_band` (`record.rs`) | the encoded-to-charge factors of statement 3: below 3 for an OR slot, below 2 for an LWW value | CI (`cargo test`) |
| `an_entry_above_the_engine_limit_refuses_the_whole_batch` (`rocks_engine.rs`), `an_oversized_put_at_commit_is_inconsistent` (`engine_store_tests.rs`) | statement 5 with lowered limits: a value, a put key and a delete key above them refuse the whole batch; at the commit the refusal is `inconsistent` and names the largest put | CI (`cargo test`) |
| `a_value_above_u32_max_is_refused_not_dropped` (`rocks_engine.rs`, `#[ignore]`) | statement 5 at RocksDB's real limit: a value of `u32::MAX + 1` bytes beside a small put; before the check the small put was stored, the large one absent and the write `Ok` | by hand, recorded with each change to the check |

**Not claimed.**

- **One in-place mutation that grows a slot by more than `C/2`** from at or below the clone
  threshold is admitted past the cap (statement 3's `ERROR` arm); none is known, and no ingress
  path reaches it. Should a slot ever pass RocksDB's limit, statement 5 stops the node with exit
  72, `cause="inconsistent"`, instead of losing the write.
- **A slot written past the cap before this check** stays readable and can shrink; it refuses
  every growing write until it is below the cap again.
- **A push of many entries over the cap** may end before its last entry. Each refusal clones and walks
  its slot, so after each the push gives its task back and the operation's time limit (5 s by default)
  can cut it. What it merged, announced and counted before stays; the entries behind the cut wait for
  the client's next connection (TODO-981), and if the refused entries before them use up the limit
  there too, the push is cut at the same place again. No prune pass is asked for, and the operator line
  for this reason, written when the merge ends, is not written. One refusal itself is not cut.
- **To the client both refusals are temporary** (the transient `internal`): it keeps resending a
  doomed op. A permanent error kind is out of scope.
- **Early exhaustion.** A promise whose write is refused after admission (a WAL append failure, a
  store failure, a tenant close), a put coalesced into a remove before its flush, and the ids a
  failed batch planned stay counted until a later plan re-plans them or the node restarts, so
  exhaustion can be reported that many maps early, only at the boundary. Below the boundary an
  existing map whose row is not cached is promised without a read; at `u32::MAX − 1` that promise
  makes a new map be refused until the existing map's put commits, although an id is free.
- **The map-id space is a lifetime limit** of 2³² − 1 ids per store; a tenant or map drop returns
  none.
- **A direct inner-store write near exhaustion** (`DurablePolicyStore`, `add_backup`) is refused
  rather than take a promised id; its caller sees the error. The backup pass-throughs are not
  admitted by the write-behind; the inner store checks their names in `write_ops`.
- **The charge is an estimate.** The cap bounds the charge; the encoded size is bounded through
  the factors above, not measured on the acknowledgement path.

### TG-EVI-001: An acknowledged write the store has not taken is readable on a running node

- **Scope:** `RecordStore::get` and `MapDataStore::load` / `load_slot` over a write-behind store
  whose flush task is alive; and, for the second statement, `evict_lru` in the record store.
- **Statement:**
  1. From the ack until the inner store has accepted the write, a read of the key returns that
     write — from the resident record, or, when the record is not resident, from the key's
     staging slot. Eviction does not change the answer.
  2. The narrower rule this row used to be, kept: `evict_lru` never removes a record with
     `is_dirty() == true`, where dirty means "`data_store.add` has not returned". Over a
     write-behind store `add` returns once the write is buffered, so a record is clean, and
     evictable, while its write is still on its way to the inner store; that is why statement
     1 rests on the staging slot and not on this rule.
- **Maintaining code:** for statement 1, `write_behind.rs` — `stage` before the queue insert
  (`TG-WB-007`); `put_back`, which keeps the slot of an entry the store refused
  (`TG-WB-009`); `load` / `load_slot`, which answer from the slot before they ask the inner
  store. For statement 2, `storage/impls/default_record_store.rs` dirty-skip;
  `RecordMetadata::is_dirty` is exact by write token (`stored_token != write_token`, set by
  `on_store`), not by millisecond, so a write stamped in the same millisecond as the previous
  persist stays dirty; `evict_lru` removes each snapshot candidate through
  `StorageEngine::remove_if`, re-checking under the key's lock that the resident is still clean
  and still the write the snapshot saw (SPEC-374).
- **Enforcing test:** statement 1 — `crdt.rs::an_lww_write_refused_ten_times_and_evicted_reads_the_acked_value`,
  `::a_first_lww_write_refused_ten_times_and_evicted_reads_the_acked_value`,
  `::an_lww_tombstone_refused_ten_times_and_evicted_stays_a_tombstone`,
  `::a_remove_refused_ten_times_stays_removed`,
  `::an_or_add_refused_ten_times_and_evicted_keeps_its_tag`,
  `::an_or_remove_refused_ten_times_and_evicted_keeps_its_tombstone`,
  `::a_write_of_a_key_under_retry_is_stored_with_the_refused_one`,
  `::an_or_remove_under_retry_survives_the_next_write_of_its_key`,
  `write_behind.rs::a_value_added_straight_to_the_store_is_loadable_while_refused` and
  `write_behind.rs::a_device_identity_is_presented_back_and_stays_revoked_while_the_store_refuses`.
  Statement 2 — `default_record_store.rs::evict_lru_skips_all_dirty_records` +
  `::evict_lru_skips_dirty_in_mixed_snapshot` + assertion in `eviction_cost_test.rs`;
  `::evict_lru_keeps_a_record_written_after_its_snapshot` (a write between the snapshot and the
  removal), `::a_write_in_the_mark_stored_millisecond_is_not_evicted` and
  `record.rs::a_write_in_the_stored_millisecond_is_dirty` (same-millisecond write).
- **Violation consequence:** a read returns a value older than an acknowledged write, or no
  record, on a node that is running; and for statement 2, eviction under pressure drops a
  write the store was never given.
- **Discovered by:** eviction design (pre-catalog) for statement 2; statement 1 by the review
  named under `TG-WB-009`, restated by SPEC-390.
- **Status:** decided, **enforced** — within the limits listed under "Not claimed" below.

**Not claimed.**

- **A frame the store refuses at boot.** The node serves the previous value until the next
  restart (TODO-823).
- **A value left in memory when `data_store.add` fails.** The record store writes memory before
  the store call, so a write that was not acknowledged can be read (TODO-825).
- **`evict_expired`.** It removes expired records without looking at the dirty flag; what a
  read then returns for a buffered write was not examined (TODO-827).
- **Other nodes.** Whether other nodes of a cluster see a different value for the length of
  one node's store outage was not examined (TODO-827).
- **A node whose flush task has died, or that is shutting down.** Outside the scope
  (`TG-WB-006`).
- **Memory.** A slot's memory is not returned by eviction, and the capacity counts keys, not
  bytes (`TG-WB-007`; TODO-826).

### TG-EVI-002: The in-memory engine's owned cost is a running sum read in O(1)

- **Scope:** `HashMapStorage` (`storage/engines/hashmap.rs`), the only production
  `StorageEngine`, and through it `DefaultRecordStore::owned_entry_cost`, which the eviction
  tick reads for every store every interval.
- **Statement:** `StorageEngine::estimated_cost` of `HashMapStorage` equals the sum of resident
  `metadata.cost` at every quiescent point and is read in O(1) — no per-entry walk, no cell
  lock, no shard lock.
- **Maintaining code:** `hashmap.rs` — the `cost` counter, updated by `put`, `update_in_place`,
  `put_if_absent_at`, `remove`, `remove_if` and `clear` while the key's entry guard is alive
  (an addition before the vacant insert, a subtraction before the occupied removal or inside
  the `remove_if` / `retain` closure, per entry in `clear` and never a reset); `estimated_cost`
  is one relaxed load. `record.rs` — the caller obligation on `RecordMetadata::cost`: a
  resident record's cost changes only through engine methods.
- **Enforcing test:** `hashmap.rs::estimated_cost_equals_the_resident_sum_after_every_op`,
  `::estimated_cost_reads_no_cell_lock_and_no_shard_lock`,
  `::estimated_cost_equals_the_resident_sum_after_concurrent_ops` and
  `::a_put_into_a_shard_clear_has_passed_stays_counted`.
- **Violation consequence:** eviction decides on a wrong total — it misses memory pressure, or
  evicts with none; a wrap below zero would read as about 2^64 bytes and evict everything it
  can. A walk brought back makes the idle tick O(resident records) and stalls the writers of
  every shard it holds.
- **Discovered by:** TODO-941 (the idle eviction tick was the load harness's null-arm tail),
  SPEC-408.
- **Status:** decided, **enforced**.

**Not claimed.**

- **Accuracy of `metadata.cost` against real heap use** (TODO-538).
- **The pressure path** above the high-water mark (`evict_lru`, `dirty_count`) still clones
  and sorts every resident record per store per tick (TODO-942).
- **A cell resident under two keys or two engines.** The sum assumes a cell is resident under
  at most one key of one engine; `SlotInit::Cell` comes only from the load path's pending
  entry for the same key, inserted into a vacant slot.

### TG-OR-001: `update_in_place`'s mutate closure runs at most once per call

- **Scope:** `RecordStore::update_in_place` seam (SPEC-347).
- **Statement:** one call invokes `mutate` at most once per attempt, and at most once per call
  (doc-contract, SPEC-347; attempts since SPEC-374): on a key that is durable but not resident the
  seam may make several attempts (resident probe, load, generation-checked insert), but only the
  outcomes returned BEFORE the closure (`Absent`, `Stale`) continue, and an attempt that runs the
  closure ends the call. Gauge side effects inside the closure must not double-count.
- **Maintaining code:** doc-contract + DashMap shard-lock path.
- **Enforcing test:** the literal call-counter assertion now exists —
  `or_inplace_mutate_proptest.rs::update_in_place_invokes_the_mutate_closure_exactly_once_per_call`
  counts invocations per call (`AtomicUsize`) on the insert, occupied and failed-write-through
  paths, and `::update_in_place_admits_the_take_once_shape_the_or_add_path_uses` pins the OR_ADD
  `Option::take` shape; both are mutation-proven RED against a second `mutate` call in either
  `engines/hashmap.rs` arm. The materialize path is counted by
  `::a_stale_materialize_retries_without_re_invoking_the_closure` (stale load, retry, one call),
  `::a_materialized_no_op_runs_the_closure_once_and_caches_nothing` (the prune shape) and
  `::a_key_absent_everywhere_without_init_loads_once_and_never_mutates`.
  `::new_tombstone_counted_once_across_write_failure_and_retry` covers the gauge half (no
  double-count across fail+retry).
  Scope of that evidence, stated honestly: it counts the production pair the record-store factory
  builds (`DefaultRecordStore` + `HashMapStorage`). Other `RecordStore` impls, including the trait's
  own default fallback, are not counted.
- **Violation consequence:** hidden internal retry double-applies CRDT mutations/gauge deltas.
- **Discovered by:** SPEC-347 review minors.
- **Status:** decided, **enforced** for the production store/engine pair.

### TG-OR-002: OR observers receive the documented `old_value` contract (post-image)

- **Scope:** observer fan-out on the in-place OR write path.
- **Statement:** `update_in_place` passes the post-image as "old value" (documented, intentional);
  no observer may silently depend on a pre-image. On the materialize path (a durable key that was
  not resident) the sequence is `on_load(pre-image)` then `on_update(post, post)`, never `on_put`.
- **Maintaining code:** SPEC-347 doc-contracts.
- **Enforcing test:** shape-only — the differential proptest matches notification COUNTS across
  legacy/in-place paths; content assertion on `old_value` is `NAKED (TODO-602)`. The materialize
  order is pinned by `default_record_store.rs::materialize_fires_on_load_then_on_update` and its
  Merkle leaf by `::materialize_merkle_leaf_is_the_leaf_of_old_union_op`.
- **Violation consequence:** a future observer reads `old_value`, silently gets wrong data.
- **Discovered by:** extraction pilot audit.
- **Status:** decided (scoped); enforcement shape-only.

### TG-OR-003: OR delta-fold recovery is semantic-set-equivalent to the snapshot path

- **Scope:** `OrDelta`/`OrDeltaFold`, wired on the RECOVERY READ side: `WalRecovery::prepare_entry`'s
  `WalOp::OrDelta` arm and `impl OrDeltaFold for WalRecovery`. The matching WRITE side is live:
  `WriteBehindDataStore::add_with_witness` frames an OR mutation as `WalOp::OrDelta` when its
  `TOPGUN_OR_DELTA_WAL` arming flag is on **and** the mutation point handed it a witness; a `None`
  witness or a disarmed flag still frames a full snapshot, so both frame kinds remain reachable in
  production and both are in scope for this invariant.
- **Statement:** folding any op sequence through the delta path and the full-snapshot path yields
  equal `or_map_semantic_view` (live set + tombstones + pruned), with the durable store as fold
  base and snapshot frames as in-order absolute-set inputs. In a store-mode replay batch the fold
  base of a key an earlier frame of the batch wrote is that frame's value, read from the batch's
  own-batch overlay, which makes batched replay equal to per-frame replay; the fold itself stays
  one delta at a time.
- **Scope note (`TG-WAL-015`):** both paths see only the frames above their key's stored record
  version; a delta or snapshot frame at or below it is discarded before any fold or replace, so a
  frame applied again changes nothing on either path. The equivalence is stated over the frames
  the version gate admits.
- **Maintaining code:** types + oracle landed (SPEC-346); fold delegates to the live apply path
  (single-algebra rule, SPEC-349 R-mandate). That path now has a named anchor: `crdt.rs::apply_or_delta`
  — the ONE extracted pure apply of the add-wins / remove-wins / prune algebra, which the live OR_ADD,
  OR_REMOVE and epoch-prune call sites all route through (SPEC-349a). The delta fold must delegate to
  that symbol rather than re-implement the algebra; a second hand-written copy is what this invariant
  forbids, and the symbol is what SPEC-349b's delegation is checked against.
  The WRITE side is maintained code too: `storage/datastores/write_behind.rs`'s `add_with_witness`
  and `wants_or_witness` overrides — the ONE production emitter of `WalOp::OrDelta`, gated by
  `WriteBehindConfig::or_delta_wal` — and the witness-capture point on `service/domain/crdt.rs`'s
  OR write path, which produces the mutation the frame carries. A second store-side override of
  either method is a second framing decision, and the package-wide symbol count hosted in `crdt.rs`
  is what forbids one appearing unnoticed.
- **Enforcing test:** the `tg_or_003_*` case family in
  `packages/server-rust/src/storage/datastores/wal_harness/cases.rs` — a case family on the
  cross-incarnation harness, driven through its existing `Driver` and reference model, NOT a fork.
  14 cases: `tg_or_003_ac1_recovery_equivalence_over_every_fold_base_shape` (all three R1.3 fold-base
  shapes — durable `OrMap`, absent, legacy `OrTombstones` — plus the tombstone-bytes gauge via the real
  `storage::record::reconcile_tombstone_bytes` boot walk), `…ac3a…` (snapshot above the watermark with
  an empty store), `…ac3b…` (snapshot-only legacy window), `…ac3c…` (absolute-set: a snapshot
  tombstoning a live durable tag), `…ac3d…` (cross-kind/legacy base under a delta, post-state pinned
  literally), `…ac4…` (`Prune` as pure tombstone-set subtraction), `…ac5…` (single-algebra
  behavioural: remove-wins suppression of a re-added tombstoned tag), `…ac16…` (the injection rides the
  observed append seam only), `…ac2…` (stranded base + re-fold idempotency across the commit of the
  watermark row + segment GC; no crash between a flush and its watermark is tested because none
  exists — the row is committed with the records, proven by
  `store_mode_tests.rs::a01_a_commit_is_one_engine_write_holding_its_records_and_its_watermark_rows`
  and `a18_a_kill_inside_or_right_after_a_commit_loses_no_acked_write`, and the re-fold of a window
  from its durable base by `batched_replay_tests.rs::c02_batched_replay_equals_per_frame_replay` and
  `c08_…_under_refusals`), `…ac7b…` (the non-subsuming survivor's carry-forward route), `…ac9…` (delta-frame
  construction stays inside its sanctioned home — ADVISORY ONLY, an early warning that names the
  offending file at review time, with **nothing stronger standing behind it**: the tier-P append
  refusal that used to hold the property at frame level is retired, because the sanctioned emitter
  would have fail-stopped on its first OR write),
  `…ac9_injected_frames_carry_the_golden_on_disk_shape…` (the harness's synthetic frames bound to the
  checked-in golden bytes), `…ac10ii_b…` (legacy `Store`/`Remove`-only replay), `…ac11d…` (re-replay
  of an applied OR frame is a no-op on set AND gauge — the OR merge-idempotency residual).
  Batched replay: `wal/batched_replay_tests.rs::c02_batched_replay_equals_per_frame_replay` (generated
  windows of LWW, remove, OR snapshot and delta frames, several of one key per batch, against
  batches of one frame and against per-frame `replay_entry`) and `c08_…_under_refusals` (the same with
  refused records and refused commits); removing the own-batch overlay reddens c02.
  Mutation-proven: deleting the fold's `normalize_to_or_map` call reddens exactly the non-`OrMap`
  base-shape arms while the `OrMap`-only cases stay green; and dropping `apply_or_delta`'s tombstone
  dedup reddens exactly the re-fold arms.
  Limit of the `…ac9…` belt, recorded rather than left implicit: a construction hidden behind an
  `include!` of a non-`.rs` fragment, a macro, a build-script body or an aliased import the
  classifier does not model passes the scan **and nothing catches it afterwards**. That is why the
  belt is labelled advisory above, and why what actually binds at the byte level is named separately:
  the fold equivalence measured by the cases here, the store-boundary emission proof in
  `write_behind.rs`, and the checked-in golden bytes the emitter's own output is pinned to.
- **Violation consequence:** silent post-crash divergence of OR state — the class the oracle was
  built to kill.
- **Discovered by:** SPEC-346 design.
- **Status:** decided, **enforced** on both sides. The synthetic-frame caveat is RETIRED: the reader
  has now folded frames a REAL producer wrote — the store-boundary emission proof drives the live
  write-behind emitter into a real `WalWriter` and asserts the emitted variant on disk. The
  simulation recovery case runs the same churn through a crash under BOTH settings of the framing
  switch and requires the two recovered states to be semantic-set equal; it asserts framing only
  through a **byte-total divergence** between the two runs, because the belts forbid that module
  naming the variant. *(That divergence is load-bearing, not decoration: without it a write path
  that stopped delivering a witness would frame snapshots on both sides and the differential would
  pass while comparing a store against itself.)* The harness still synthesises frames,
  but by choice rather than necessity: synthesis is what lets a case place a delta on a fold base a
  real write reaches only when interrupted at the right instant. Landing the reader first remains the
  right order, for the reason that has not changed — an unfoldable delta frame on disk is a
  permanently lost mutation, not a self-healing one.

### TG-OR-004: The tombstone-bytes gauge tracks the REAL add and prune paths, test-isolatable

- **Scope:** `ProcessGauge`/scoped sink (`storage/tombstone_gauge.rs`, SPEC-351).
- **Statement:** `add_tombstone_bytes` fires on the real OR-remove path and `sub_tombstone_bytes`
  on the real epoch-prune path (mutation-proven both directions); tests bind task-local isolated
  gauges — no order-dependent global reads; negative controls never read a shared counter.
- **Maintaining code:** `record.rs` fns delegating through the scoped sink resolver, plus the two
  counter call sites in `crdt.rs`: `add_tombstone_bytes` inside the OR_REMOVE mutate closure's
  new-tombstone guard, and `sub_tombstone_bytes` in `crdt.rs::prune_epoch_tombstones`'s post-write
  `Ok(_)` arm behind `dropped`. Both deliberately sit OUTSIDE the extracted pure apply
  (`crdt.rs::apply_or_delta`, whose counter-freeness is itself asserted, behaviourally by
  `crdt.rs::or_apply_moves_no_tombstone_bytes_on_any_arm` and structurally by
  `::or_apply_body_names_no_tombstone_byte_counter`). That purity rule is NOT
  permission to move them into it: the decrement in particular must fire only after the durable write
  succeeds, because the gauge tracks bytes actually resident, not bytes removed from an in-memory copy.
  Citations are kept line-number-free on purpose — the SPEC-349 extraction relocated the surrounding
  code, and a line citation would have drifted silently.
- **Enforcing test:** SPEC-351 suite (9 tests) — real-prune-path coverage at
  `crdt.rs::prune_epoch_tombstones`, which the long-lived prune task runs as its pass (an OR write
  only requests a wake), post-write `Ok(_)` arm (mutating that `sub_tombstone_bytes` call →
  deterministic RED), per-binding tripwire, private-counter foreign traffic control.
- **Violation consequence:** the SPEC-345 tombstone hard gate reads a fiction; the 72h soak's
  primary instrument lies.
- **Discovered by:** SPEC-351 audit C1 (the gauge was previously asserted only against a test
  mirror — the discovered hole this entry closes).
- **Status:** decided, **enforced**.

### TG-OR-005: Resident OR tombstone bytes stay under a derived ceiling (bounded) and level-stable (steady) under sustained churn at the production epoch width

- **Scope:** the epoch-scoped tombstone prune under sustained OR churn at the **production** epoch
  width (`TOPGUN_EPOCH_WIDTH` unset → 1000), with a tracked client confirming, in **non-crash runs**.
  The crash-run bound (a recovery re-stamps every live tombstone into one epoch) is not derived and is
  deferred under TODO-634.
- **Statement:** two clauses, each carrying one claim.
  **Bounded (ceiling):** resident OR tombstone bytes (`topgun_ormap_tombstone_bytes`) never exceed
  `C = K × W × b_max` with `K = 2 + ⌈S_A / W⌉` — one open epoch, the epochs that exited since the
  previous prune pass (one under the pass-latency premise), and at most `⌈S_A / W⌉` epochs held by the
  write-behind durability fence. `S_A` is the soak harness's
  `max_count_in_window(remove_attempts, A, Δ)`: the most remove attempts in any counted window, which
  spans `A` plus one sample gap plus the latency allowance `Δ`. The bound rests on two premises, both
  RECORDED and neither enforced: **A** — no write-behind sequence stays pending longer than
  `TOPGUN_WAL_WATERMARK_STALL_BOUND_MS`, which the server alarms on but does not enforce (enforcement
  tracked in TODO-689) — and **Δ (P-Δ)** — attempt-to-stamp latency ≤ the 5 s allowance
  (constant), recorded against the measured ack max (acked removes: the recorded remove-latency p99
  and max), with the un-acked count bounding what that evidence cannot see. The K in this statement is the K the cited cell measured and
  gated on; it is never re-derived from an exact-`A` count.
  **Steady (level):** the last-quarter mean lies within `0.10 × max(last-half mean, W × b_max)` of the
  last-half mean.
- **Status:** `evidenced by one pre-registered 4 h cell (spec370-plateau4h; not CI-enforced; bounded
  clause under premise A)`.
- **Evidence:** the 4 h cell `spec370-plateau4h`, data commit `3ac48cd8`
  (`packages/server-rust/benches/soak_harness/evidence/spec370-plateau4h.predicates.txt`; reading in
  `spec370-manifest.md` §3). Decision row T: `PLATEAU=TRUE`, `READING=BOUNDED_STEADY`,
  `REPLICATE=NOT_NEEDED`. The cell's lines, verbatim:
  ```
  PK-derived stamps_window_max=2774 epoch_width=1000 held_max_derived=3 ceiling_epochs=5
  PK-crosscheck csv_stamps_per_row_max=3342 stamps_window_max=2774 <=FALSE recorded_not_gated
  PK-premise=TRUE held_max_observed=2 durable_watermark_lag_max=3 held_max_derived=3
  PC-max n=241 skipped_empty=0 run_max=50002 run_max_elapsed=11820 last_half_max=50002 ceiling=115000 run_max_over_ceiling=0.435 <=ceiling=TRUE
  PL half_start=120 quarter_start=180 last_half_mean=34691.413 last_quarter_mean=34729.623 deviation_bytes=38.210 tolerance_bytes=3469.141 deviation_pct=0.110 direction=up <=tolerance=TRUE
  PH=TRUE
  PA-wal_watermark_alarm_lines=0 recorded_not_gated
  ```
- **What is measured, and what is NOT claimed.** In a committed 4 h run at width 1000
  (`spec355-w1000.*`, 2878 samples, 458 epochs, a tracked client ACKing throughout so the
  low-water mark advanced), resident bytes grew **0 → 646,306 B** and the series **ended at its
  maximum**. Eight equal windows fitted independently gave slopes of **113,657 – 244,197 B/h** with
  r² 0.70–0.97 and **no decay** (W8 is 37 % above W1), against a 512 B/h gate bound. **No plateau
  was found within the measured horizon.** This is deliberately *not* stated as a proof of
  unboundedness: a 4 h observation cannot exclude a bound at some higher level or longer horizon,
  and wording it as a refutation would invite a future reader to stop looking for the real bound.
- **The prune is NOT dead — it falls behind.** Across the same committed series the gauge
  decrements on 33.5 % of steps, freeing 299,349 B over the run, so the prune fires. Its **reclaim
  fraction** (freed ÷ added) degrades with both width and elapsed time. **HEAD runs only:**
  **≈95–98 %** at widths 100/300, **≈80–92 %** at width 1000 over 1800 s, and **33.1 %** at width
  1000 over 4 h. The pre-family arm is *worse* at every width and is not inside those ranges
  (86.7 % at width 100; 66.4 % / 80.9 % at width 1000), so the ranges are a HEAD-only summary, not
  a binary-agnostic one. Two caveats travel with the numbers: the CSV samples at 60 s, so the gross
  added/freed columns are **lower bounds** (the *net* column is exact and the cadence is identical
  across every run), and the temporal limb compares `n = 2` at 1800 s against `n = 1` at 4 h. That
  degradation, not a dead prune, is what this entry is open on.
- **Not a regression.** A pinned pre-SPEC-349-family server (`181723d0`) is *worse* at this width,
  n = 2 vs 2 with disjoint ranges (level 55,787 vs 37,670, t = 11.88; slope 191,961 vs 65,049,
  t = 4.56). **That claim stops at the pin's own date (2026-07-27) and is not a statement about the
  whole history:** the 2026-07-13 → 2026-07-27 interval — which contains two OR-path merges — is
  **un-probed**, and is owned by `TODO-634` as a diagnostic-on-demand task with a runnable protocol.
  Do not read "not a regression" as "characterised all the way back".
- **Maintaining code:** `crdt.rs::prune_epoch_tombstones` and the epoch frontier it consumes
  (`tombstone_frontier_impl.rs`). Citations are kept line-number-free on purpose, per `TG-OR-004`.
- **Enforcing test:** `NAKED — evidenced by a pre-registered 4 h soak cell
  (packages/server-rust/benches/soak_harness/evidence/spec370-manifest.md §3); no CI-run test proves the
  bound; the harness gate that asserts it runs only in soak runs; premise A is not enforced (TODO-634, TODO-689)`.
- **Violation consequence:** the soak harness reds on the SPEC-370 tombstone clauses — the level
  ceiling (run max > `C = K × W × b_max`) or level stability (last-quarter mean outside the band
  around the last-half mean) — and on a long-lived node resident tombstone bytes would exceed the
  derived ceiling `C`.
- **Distinct from `TG-OR-004`, which is gauge FIDELITY** (does the counter track the real add/prune
  paths), **not BOUNDEDNESS** (do the bytes stay bounded). A red tombstone gate is **not** evidence
  against `TG-OR-004`; **do not flip it.** `TG-OR-004` is `decided, enforced` and this measurement
  in fact *depends* on it holding — the numbers above are only meaningful because that gauge is
  known to track the real paths. The distinction is sited here, not only in a spec, because
  `TG-OR-004`'s own Violation-consequence text reads "the SPEC-345 tombstone hard gate reads a
  fiction", which is exactly the row a future reader confronting a red tombstone gate lands on and
  is tempted to flip.
- **Caveat on the gate that surfaced this.** The 512 B/h clause is a **last-half OLS slope**, i.e. a
  rate detector, and SPEC-355 measured it to be an unreliable one at this workload: two *identical*
  width-100 runs gave slopes 4.6× apart with a second instrument flipping sign, and the gate's
  verdict is non-monotonic in width (FAIL at 100, PASS at 300, FAIL at 1000). When a prune fix
  lands, the bound must be re-derived with a **level/ceiling** estimator rather than re-armed on the
  same slope statistic. The soak harness gate is now a derived level ceiling plus level stability;
  the 512 B/h slope is report-only. The harness's S_A measurement under-counted the server stamp
  proxy by up to 20 % in the evidencing cell; the error tightens the ceiling (TODO-690).
- **Discovered by:** SPEC-355 (R3.2's pre-registered 8-window plateau test), resolving TODO-630.
  Evidence: `packages/server-rust/benches/soak_harness/evidence/spec355-manifest.md`.

### TG-OR-006: The per-epoch prune record is exit-path exhaustive and gauge-neutral

- **Scope:** the per-pass / per-epoch prune record emitted around
  `crdt.rs::prune_epoch_tombstones` and the observer that renders it
  (`tombstone_frontier.rs` contract, `tombstone_frontier_impl.rs` implementation), armed by
  `TOPGUN_PRUNE_RECORD`.
- **Statement:** two claims about the *instrument*, not about the prune it measures.
  **(a) Exit-path exhaustive:** every tombstone ref the sweep considers leaves through exactly one
  counted exit —
  `considered == dropped + matched_nothing + absent + restored_read_error + restored_evicted +
  restored_write_error + restored_cancelled` — and that identity holds on **every** exit path,
  **including a pass dropped (cancelled) before it settles a ref**: the pass guard re-indexes each
  still-unsettled ref as its `Drop` runs and counts it as `restored_cancelled`, so a ref that
  quietly stops being accounted for can hide neither behind a falling reclaim fraction nor behind a
  cancellation. **(b) Gauge-neutral:** arming the record moves no tombstone bytes and
  reclaims no differently — the same workload run armed and disarmed yields identical isolated
  gauge deltas and an identical reclaim outcome, and the single `sub_tombstone_bytes` call stays in
  `prune_epoch_tombstones`'s post-write `Ok(_)` arm behind `dropped` while the recorder body names
  no tombstone-byte counter at all.
- **Maintaining code:** the exit enum and the record structs (`tombstone_frontier.rs`), the
  metrics-emitting and null observers plus the single arming read at `TombstoneFrontier::new`
  (`tombstone_frontier_impl.rs`), and the ledger inside `crdt.rs::prune_epoch_tombstones`.
  Citations are kept line-number-free on purpose, per `TG-OR-004`.
- **Enforcing test:** `prune_exit_ledger_sums_to_considered` (the seven-exit identity, each exit
  driven exactly once), `cancelled_prune_pass_restores_every_unsettled_ref` (the cancelled limb),
  `prune_guard_drop_is_panic_free_and_gauge_neutral` (guard `Drop` panic-free, naming no
  tombstone-byte counter) and `prune_record_armed_disarmed_gauge_neutral` (limb (b)), in `crdt.rs`.
  With the default store a key evicted between the prune's residency check and its write completes as a durable
  removal (`Dropped`); `restored_evicted` is reachable only for a store whose `update_in_place` cannot
  materialize the key, and is driven by
  `prune_restores_the_ref_when_the_store_cannot_materialize_the_evicted_key` (SPEC-374).
- **The pass-siting premise is enforced by the identity TOGETHER WITH its two count pins, not by the
  sum alone.** `passes == empty_drains + nonempty_drains` is pinned alongside `nonempty_drains == 1`
  and `empty_drains >= 1`, because a pass observation made *conditional on work* survives the bare
  sum as `1 == 0 + 1`; only moving the observation **into the loop body** breaks the sum (six passes
  for one drain). Do not read the sum identity as going RED on any mis-sited pass — it does not, and
  the two count pins are what close that hole.
- **Violation consequence:** the prune record becomes an instrument that either loses refs between
  its exits (so a degrading reclaim fraction has no attributable cause) or perturbs the very
  tombstone bytes `TG-OR-004` tracks — in which case every measurement taken with the record armed,
  including SPEC-356b's classification, is reading its own footprint.
- **Distinct from both neighbouring OR rows, and the three-way split is sited here on purpose:**
  `TG-OR-004` is gauge **FIDELITY** (does the counter track the real add/prune paths), `TG-OR-005`
  is **BOUNDEDNESS** (do the bytes stay bounded under sustained churn), and this row is
  **INSTRUMENT NEUTRALITY OF THE NEW RECORD** (does adding the record change what those two
  measure). A red `TG-OR-005` is evidence against neither of the other two.
- **Discovered by:** SPEC-356a (the instrument half of the TODO-634 prune-record family).
- **Status:** decided, **enforced**.

### TG-OR-007: A write on a durable key merges into the durable value, whatever the key's residency

- **Scope:** every production insert path of the record store — the in-place write seam
  (`DefaultRecordStore::update_in_place`) and `get`'s load path — and the removals that race them
  (`remove`, `evict_lru`, graceful-shutdown `hard_flush`); SYNC OR ingest
  (`SyncService::handle_ormap_push_diff`).
- **Statement:** on every production insert path, a mutation on a durable key merges into the key's
  durable value, and a value read from the data store is inserted into the engine only if no removal
  of that key intervened since the read began; residency (resident, evicted, post-restart) and
  concurrent reads never change the result. `evict`, `evict_all`, `evict_expired` and `clear` can
  drop dirty records and are outside this invariant; none has a production caller. A slot cell
  loaded from a pending write (`TG-WB-003` (c)) is re-adopted only through the same
  generation-checked insert, so a removal that intervened between the read and the insert refuses
  it exactly as it refuses a loaded value; a staged delete stops `load_slot` answering the cell.
- **Per path, for the pending key's cell C** (g = the vacancy generation read before `load_slot`;
  every insert of C is `SlotInit::Cell(C)`, generation-checked under the entry lock):
  (i) `update_in_place` materialize — an eviction after g ⇒ `Stale` before the mutation, the retry
  reloads the still-staged C; a reader's insert of C first ⇒ the writer mutates that same C in
  place; REMOVE is excluded by the per-key writer; a flush of C's older entry encodes C before or
  after the mutation (lead, never lag). (ii) `get` load (also the prune's non-resident `get`) — a
  REMOVE staged after the load either removes the inserted C in `engine.remove` or moves g ⇒
  `Stale`, answered but never cached; an eviction after g ⇒ `Stale`; a writer's insert first ⇒
  `Resident`, the writer's C. (iii) eviction (`evict_lru` → `remove_if`, `evict`, `evict_all`,
  `evict_expired`) — drops only the engine's `Arc` and bumps g; entry, staging and an in-flight
  flush keep C; a write stamped on C after `evict_lru`'s snapshot is read under entry → cell and
  keeps the key (`TG-EVI-001`). (iv) REMOVE — the staged delete replaces the queue entry and the
  staging slot, both dropping C, so C is never re-adopted; `engine.remove` drops the engine's `Arc`
  and bumps g; a reader that loaded C before the delete is removed or refused `Stale` as in (ii).
- **Maintaining code:** `DefaultRecordStore::update_in_place` (resident probe, then load and a
  generation-checked insert, retried on `Stale` a bounded number of times, then a retryable error);
  `get` inserting through `StorageEngine::put_if_absent_at`; the engine's striped vacancy generation,
  advanced by every removal under the key's lock, also for an absent key; `remove` staging the
  durable delete before it empties the engine; REMOVE holding the same per-key writer as the
  in-place OR writes (`crdt.rs`); `hard_flush` joining the flush loop before it drains (SPEC-374);
  for slot cells, `MapDataStore::load_slot` (the write-behind answers the staged cell,
  `Loaded::Cell`) in the materialize loop and in `get`, and the cell-aware inserts
  `StorageEngine::put_if_absent_at` / `update_in_place` taking `SlotInit::Cell` (SPEC-373b);
  SYNC OR ingest holding the shared per-key writer for every entry — across the gate check, the seam
  call (load, mutate, staging) and the OR_ADD broadcast — and merging through `update_in_place`
  (init an empty `OrMap`, the closure returns `changed: true`, no witness); that writer is the same
  `Arc` as `CrdtService`'s in the server binary and in the simulation (`sync.rs`). The in-memory lost
  update on a resident key (the thread-parallel window) is excluded by the in-place merge running
  under the engine's per-key entry lock.
- **Enforcing test:** `crdt.rs::or_add_on_non_resident_key_keeps_the_durable_entries`,
  `::or_remove_on_non_resident_key_keeps_the_other_durable_entries`,
  `::or_add_after_eviction_keeps_the_durable_entries`,
  `tests/non_resident_or_restart.rs::first_post_restart_or_add_keeps_every_earlier_value` (real
  process, kill -9); `default_record_store.rs::reader_does_not_cache_a_load_that_an_eviction_superseded`,
  `::reader_does_not_cache_a_load_that_a_remove_superseded`,
  `::reader_between_the_steps_of_a_remove_does_not_resurrect_it`;
  `crdt.rs::remove_during_a_materializing_or_add_is_not_undone`,
  `::or_add_between_the_steps_of_a_remove_does_not_resurrect_it`;
  `write_behind.rs::hard_flush_applies_a_later_remove_after_the_loops_in_flight_store`.
  On a staged cell (the same races, the reader or writer taking `Loaded::Cell`; each asserts the
  `load_slot` park was hit exactly once): `default_record_store.rs::reader_does_not_cache_a_load_that_an_eviction_superseded_on_a_staged_cell`,
  `::reader_does_not_cache_a_load_that_a_remove_superseded_on_a_staged_cell`,
  `::reader_between_the_steps_of_a_remove_does_not_resurrect_it_on_a_staged_cell`,
  `::evict_lru_keeps_a_record_written_after_its_snapshot_on_a_staged_cell`;
  `crdt.rs::remove_during_a_materializing_or_add_is_not_undone_on_a_staged_cell`,
  `::or_add_between_the_steps_of_a_remove_does_not_resurrect_it_on_a_staged_cell`. Re-adoption of
  the cell, AC-2b together with AC-2d:
  `default_record_store.rs::an_or_add_adopts_the_staged_cell_of_an_evicted_pending_key` (the cell
  taken before the eviction is the slot's cell after the OR_ADD — catches a copying adoption) and
  `::an_evicted_cell_is_re_adopted_while_its_flush_is_pending` (the engine holds the queued
  entry's cell after `op2` and the flush persists every op — catches a fresh cell beside the
  queued one, not a copying adoption, which AC-2b covers).
  SYNC OR ingest (`crdt.rs::tests::non_resident_writes::`): `push_during_a_remove_does_not_resurrect_it`,
  `::push_across_an_evicted_or_add_keeps_the_acked_add`,
  `::push_with_a_failed_load_keeps_the_durable_value`,
  `::push_between_the_steps_of_a_remove_does_not_resurrect_it`,
  `::push_and_or_add_stage_in_mutation_order`.
- **Violation consequence:** the first OR write on a key after a restart or an eviction replaces the
  key's durable value with a one-op slot (every earlier entry and tombstone lost, unrecoverable from
  the WAL once its segments are collected), or a removed value is resurrected by a stale read; a
  SYNC push resurrects a removed key or loses an acked OR op.
- **Discovered by:** TODO-700 (red tests), SPEC-374; extended to slot cells by SPEC-373b; SYNC OR
  ingest by SPEC-375.
- **Status:** decided, **enforced**.

### TG-OR-008: The live OR census equals the entries the OrMap slots hold, whatever their residency

- **Scope:** the process live OR census (`storage/tombstone_gauge.rs` sink, `record.rs`
  `add_live_census` / `sub_live_census` / `set_live_census` / `live_census`), exported on every
  `/metrics` scrape as `topgun_ormap_live_entries`, `topgun_ormap_live_tag_bytes` and
  `topgun_ormap_live_census_seeded` (internal series, like `topgun_or_prune_*`).
- **Statement:** for every state reached through `OR_ADD`, `OR_REMOVE`, the epoch prune, SYNC OR
  ingest, and a `REMOVE` or LWW `PUT` of a key whose slot is resident when the write reaches
  memory (a `REMOVE` after its store write, a `PUT` after its admission and before its store
  write), `live_entries` is the number of entries over all `OrMap` slots and `live_tag_bytes` the
  sum of their `tag.len()`, whether a slot is resident or evicted; after a restart with
  `seeded = 1` the same holds for the recovered state. A `REMOVE` whose store write fails and a
  `PUT` refused at its admission change neither the slot nor the census. **Known exceptions:** a
  `REMOVE` or LWW `PUT` of a key whose `OrMap` slot is not resident at that moment — never loaded,
  or, for a `REMOVE`, evicted while its store write awaited — drops entries the server does not
  see (TODO-874); a `PUT` whose write-through is refused after it reached memory (the refusals
  `TG-WB-011` does not claim) has replaced the slot without subtracting it (TODO-992). Either way
  the census stays too high by those entries until the next restart re-seeds it.
- **Maintaining code:** `crdt.rs::apply_or_delta` reports `live_removed` and stays counter-free;
  the OR_ADD and OR_REMOVE mutate closures charge it under the key's writer, beside the
  tombstone-bytes charge; `REMOVE` and LWW `PUT` subtract the old `OrMap` value `remove` / `put`
  return; SYNC OR ingest (`sync.rs`) charges each entry it drops or pushes inside its merge loops;
  `reconcile_tombstone_bytes` sets the census absolutely in its one boot walk and marks it seeded
  only when the walk completes; eviction, rehydration and WAL replay never move it.
- **Enforcing test:** `crdt.rs::proptest_live_or_census_matches_the_materialized_or_slots` (256
  cases, census against the materialized slots after every step);
  `record.rs::reconcile_seeds_the_live_census_to_the_durable_primary_ormap_entries`,
  `::reconcile_that_stops_early_leaves_the_live_census_unseeded`;
  `metrics_endpoint.rs::metrics_handler_exports_the_live_or_census_of_the_bound_sink`;
  `tombstone_gauge.rs::the_process_live_census_hot_methods_are_atomics_only`.
- **Violation consequence:** a soak series reading the census to count live OR entries reads a
  number that drifts from the store, and its predicates decide on it.
- **Discovered by:** SPEC-397b (TODO-732: the soak census needed a live count the server did not
  keep).
- **Status:** decided, **enforced** except the TODO-874 paths.

### TG-OR-009: A client OR add is stored under its own tag, and an add whose tag the slot already holds changes no entry

- **Scope:** the `OR_ADD` branch of `apply_single_op` (`service/domain/crdt.rs`) on the three
  client branches of `handle_client_op` and `handle_op_batch` — a WebSocket connection, HTTP
  `/sync` with a principal, anonymous HTTP `/sync` (only without a secret, `TG-AUTH-003`;
  `StampPolicy::Mint`). The trusted branch keeps
  the caller's stamp and tag and replaces an entry of that tag, so a forwarded op converges on
  every node.
- **Statement:** the server mints the add's stamp and keeps the op's tag, value and TTL; the TTL
  is anchored at the minted stamp. Decided on the key's slot, under the key's writer: (a) a tag the
  slot holds as a tombstone suppresses the add; (b) a tag the slot holds live with a value equal
  as stored — structural equality of the stored `Value`, floats by bit pattern — changes no entry
  and keeps the stored stamp and TTL; (c) a tag the slot holds live with another value, and a tag
  the slot does not hold that the leaf cannot take (empty, or holding `|` or `#`), are replaced by
  the tag of the minted stamp; (d) otherwise the entry is added under the op's tag. Every entry
  goes through `apply_or_delta`, so a minted tag the slot holds is suppressed (tombstone) or
  replaced (live), and a slot never holds one tag twice. (a) and (b) send no event to anybody but
  the sender ((e)) and record no journal row, and re-persist the slot as a full snapshot; every
  outcome is acknowledged as a success, and no client add is refused for its tag. The op path
  carries no forgotten-client gate.
  (e) *A removed tag is named to its sender.* An add that came over a WebSocket connection and is
  accepted without storing an entry, although its tag is certainly removed, is answered with a
  `SERVER_EVENT` `OR_REMOVE` of the map, the key and the tag, one per add, queued on that connection
  ahead of the `OP_ACK` that covers the add and after the exchange's `OP_REJECTED` frames. It is sent
  whatever else the exchange ends in, a transient `ERROR` without an ack included; a sub-batch that
  fails as a whole is not acknowledged, and its events may be missing. The event goes to no other
  connection, writes no journal row, changes no record and makes no tombstone; in every other case
  the answer is byte for byte the ack alone. *Certainly removed,* decided under the key's writer:
  for an add that was applied, the merge met the add's own tag as a tombstone (a suppressed minted
  tag says nothing about the add's own), and nothing is read again; for a replay skipped by
  `TG-SYNC-005`, one read of the slot shows the tag as a tombstone (a legacy `OrTombstones` slot
  counts), or does not show it at all while the op was skipped by a **mark** and the store is not
  the null store, which forgets evicted records. A mark is evidence that this store applied an op of
  that id, map and key; that it was an add of this tag follows only from the client's contract (one
  id, one op; one tag, one add) and is not checked. A floor proves only that some ack accepted the
  op, so an absent tag below a floor is not named. The event names the tag the op carries, whoever
  added it; the server does not know whose tag it is. A live tag is never named, and neither is one
  the leaf cannot take: for a skipped replay its absence proves nothing, since the value was stored
  under a minted tag, and an add suppressed by such a tag in an old slot gets the ack alone by the
  same rule. When the slot of
  a skipped replay cannot be read, the add is refused with the transient `Internal` error and keeps
  its mark, so the next copy is skipped and looked at again.
  (f) *An unanswered add leaves the TS client as its op and in no other way.* No `ORMAP_PUSH_DIFF`
  carries a record whose tag has an op in the op log without a final answer; the other records and
  the tombstones of the key go as before, and a key with no record left to push is skipped unless it
  hands back a lost remove. Once the op was accepted, refused for good or dropped, the next walk
  pushes the record like any other. So a WebSocket device whose add was applied, removed and pruned
  while its ack was lost does not bring the value back as long as the server holds the mark, whether
  the answer to its resend comes before, during or after its walk: while the op has no answer it does
  not push the record, and with the answer it has the remove.
- **Not claimed:**
  - An add replayed after its tombstone was pruned is applied again. The prune waits for the device
    that made the add, over restarts too, unless it is one of those listed under Not claimed of
    `TG-OR-010`. From a device whose claim is
    live (it confirmed the covering epoch on equal roots while the add was pending) it is fanned
    out and journaled and stays live until that device's next walk pushes the tag back as the
    key's tombstone. From a device with no live claim it stays, unless a healing client syncs the
    map again — one that carries the `mirrorKeyTombstones` heal of the TS client and keeps its
    tombstones in persistent storage.
  - (e) for a tag whose tombstone is pruned and whose mark is lost (a restart, an eviction, another
    node, a caller without a scope: `TG-SYNC-005`), which is only from a device the prune did not
    wait for (Not claimed of `TG-OR-010`): the resend is applied as a new add, and the removed value
    is back for everyone. A device that confirmed the tombstone keeps it in its stored set, whatever
    the server prunes, and is not affected. A tag that is removed and pruned after the look and before
    the sender's next walk. An HTTP `/sync` client, which is told nothing:
    it shows the value until its next WebSocket start.
  - (e) and (f) for a second tab that still holds the row of an op the first tab got the ack for
    (TODO-1096), once the tombstone is pruned.
  - (f) for an add whose commit has not returned, or that waits for room in the op log: it has no op
    yet, and a walk can push it, so the op that follows finds no mark. Held back too, the only copy of
    an add would stay on the device for as long as its storage does not answer. The same for the adds
    of a stored op log that could not be read, until a start reads it; for an add whose commit was
    rejected although its row was written; and for a second tab that shows the value but read the op
    log before the add was in it.
  - (f) after a crash between the delete of an answered add's row and the write of the remove that came
    with the answer: the value is stored without an op. The next start is answered with a full resync,
    which drops it (`TG-OR-010`), not (f).
  - An op that ends without the answer of (e): refused for good because the policy changed after the
    first copy, or given up by `drop-oldest`. Its record stays, and the next walk pushes it.
  - That a tag named by (e) is still removed when the event is sent: another op of the same tag, or a
    push of a device below the prune, can bring it back after the look. What came back is the removed
    value; the sender takes the event as the tag's tombstone, and its next walk hands that back.
  - An event for an op that breaks the contract above (a tag nobody added, sent under an id already
    applied to the key, is named as removed); what a sender can learn that way is in `TG-AUTHZ-001` (6).
  - An add delivered for the first time after its tombstone was pruned is applied like any other.
    With (f) and the order of the ops of one tag (`TG-SYNC-004` (f)) a TS client gets there only by
    a push that (f) does not cover. On a forgotten device it stays. A device that holds the
    tombstone hands it back on its next walk of the key; if a full resync comes first (a reload
    under active protection is answered with one, TODO-739), it drops the tombstone and the value is
    back for everyone.
  - The walk of the TS client pushes every live record the server lacks (`TG-MRK-002`), but for those
    of (f), and not only those of a key the server lists. So a device that never heard of a remove
    brings the value back in every case where the server lost both the add and the remove, or was
    restored from before both, also when nothing of the key is left there. Nothing in that store
    contradicts the device. It ends when a device that holds the tombstone syncs again.
  - Two live clients configured with one `nodeId` can mint one tag for two adds: equal values
    collapse into one entry, and an add of a tag the other removed is suppressed.
  - A released client whose configured `nodeId` holds `|` or `#` makes inadmissible tags; its adds
    keep a minted tag, and the duplicate its next walk pushes back.
  - The fan-out of an add whose first apply was cut after its mutation (a panic, a timeout, a
    write-through refused after the mutation): the replay changes nothing and sends no event.
  - The per-add cost of a client whose tags do not ascend. An add under such a tag costs what the
    trusted and push paths already pay for it: measured on a Mac (`or_write_path`, tags `r{i}`
    against the server's ascending minted ones), 1.66–1.8× per add on slots of 10 000 and 20 000
    entries, equal to the trusted arm sending the same tags. SDK tags
    (`{millis}:{counter}:{nodeId}`) ascend.
  - `ORMAP_PUSH_DIFF` with a known tag and another value keeps the stored value and drops the
    pushed one. For a tag the slot holds the push sends no event, as an op replay sends none; the slot
    is written again all the same, which stores one whose earlier write failed. A record whose
    first push was cut after its mutation is in the server's memory and in the leaves it answers, was
    announced to nobody and is in no root; so it is with a tombstone. The next walk of the device
    that pushed it first sends the keys of that leaf the server lacks, if the cut left any. The walk
    that then finds a leaf that lists the same as the device holds, so the next one or the one after
    it, pushes the keys of that leaf once more, which stores them. The other devices find it at their sync after that. If that
    device never syncs again, they find it only after another write of the key, and a restart before
    that loses the record or brings the removed value back. Entries stored before this rule keep their server tag
    beside a client tag a walk pushed; LWW ops, which are re-applied under a fresh stamp (TODO-1069).
- **Maintaining code:** the tag decision at the head of the `OR_ADD` merge closure in
  `crdt.rs::apply_single_op`, `same_stored_value`, `or_tag_refusal`, `apply_or_delta`, and the
  `SlotEffect` of `apply_single_op`, of which `apply_op_under_writer` fans out and journals only
  `Changed`. For (e): `nameable_or_add_tag`, `or_tag_is_removed` and `Answer::into_response`
  (`crdt.rs`); `add_answer` and `dispatch_op_batch`
  (`network/handlers/websocket.rs`). For (f): the filter in `ORMapSyncHandler.pushORMapDiff`, the one
  function every push goes through, over `OutgoingOps.isPending` (TS client).
- **Enforcing test:** `a_client_or_add_is_stored_under_its_own_tag`,
  `a_replayed_or_add_changes_nothing`, `a_replayed_or_add_after_its_remove_stays_removed`,
  `a_replay_rewrites_the_slot_it_left_unchanged`, `a_float_nan_value_replays_as_equal`,
  `a_minus_zero_value_is_not_equal_to_zero`, `an_or_add_naming_a_live_tag_with_another_value_keeps_both`,
  `a_minted_tag_the_slot_holds_is_never_held_twice`,
  `a_client_or_add_of_a_held_inadmissible_tag_is_decided_by_its_tag`,
  `a_client_or_add_with_an_inadmissible_tag_is_stored_under_a_minted_tag` (`crdt.rs`);
  for (e) `a_skipped_or_add_whose_tag_is_gone_is_answered_with_its_remove`,
  `an_or_add_a_tombstone_suppresses_is_answered_with_its_remove`,
  `an_or_add_is_not_called_removed_without_proof` (`crdt.rs`),
  `removed_tags_precede_the_ack_of_their_batch` (`websocket.rs`) and
  `a_lost_ack_does_not_bring_a_removed_value_back` (`sim/tombstone_gc_proof.rs`), each shown red on
  the tree that answers with the ack alone;
  `op_path_replay_from_a_tracked_lagging_device_is_suppressed`,
  `op_path_replay_after_prune_from_a_confirmed_device_is_applied_then_healed_by_its_push`,
  `op_path_replay_after_prune_from_an_untracked_device_is_applied` (`sim/tombstone_gc_proof.rs`);
  `a_client_or_add_replayed_across_a_partition_is_one_entry_under_its_tag` (`sim/cluster.rs`, a
  replay across a network partition and after its heal);
  integration `tests/integration-rust/or-add-client-tag.test.ts`, and the client half of the prune
  heal, `tests/integration-rust/lost-remove-heal.test.ts`; for (f), and for (e) on the client,
  `packages/client/src/__tests__/orAddReplay.test.ts` (shown red without the filter), the seeded
  schedules of `packages/client/src/__tests__/orMapStoredState.model.test.ts`, and end to end
  `tests/integration-rust/or-lost-ack.test.ts`, shown red on the server that answers with the ack
  alone.
- **Violation consequence:** a client add the server stores under a tag the client does not hold
  is pushed back as a second entry by the client's next walk, a remove the client issues before
  that walk removes nothing on the server, and every resend of the add stores one more entry,
  fans it out and journals it.
- **Discovered by:** TODO-752 (a resent add duplicated), TODO-558 (an offline remove that removed
  nothing), TODO-1069 (a replayed client op applied twice).
- **Status:** decided, **enforced**; the residues above are stated, not prevented.

### TG-OR-010: The tombstone prune waits for every device that added or confirmed, over restarts too; how far it got is on disk before the first tombstone goes, and a device below that comes back only through a full resync

- **Scope:** `TombstoneFrontier` (`tombstone_frontier_impl.rs`): `drain_prunable_tombstones`,
  `rebuild_from_durable_store`, `advance_on_ack`, `hold_tombstones_for`, `is_protection_active` and
  the cursor worker; `ReclamationRegistry::{end_sweep, restore_executed_watermark, restore_claims}`;
  `MapDataStore::{prune_boundary, raise_prune_boundary}` in the engine store and through the
  write-behind store; `handle_client_op` and `handle_op_batch` (`crdt.rs`), `handle_ormap_push_diff`
  (`sync.rs`).
- **Statement:** the prune boundary `P` is one past the highest epoch whose tombstones a prune
  pass took, 1 while none did. A device whose confirmed epoch lies below `P` may hold a value
  whose removal nothing records any more, so its claim is refused.
  1. *Written before.* A pass that takes an epoch hands its tombstones out only after the store
     holds one past the highest epoch taken, synced, in an engine commit of its own, past the
     write-behind buffer and the WAL. Only the store compares, with the value it has durably
     stored, and never lowers it; a pass calls it whatever the memory says. If the call fails, no
     slot changes, every reference goes back to the index, and a later pass calls again.
  2. *What was taken.* The executed watermark in memory rises to the same value in the lock
     section that takes the epochs out, before the call: a claim that arrives during the write is
     measured against it. A pass that takes nothing refuses nobody. Before the sweep, in the same
     lock section, a pass forgets every device whose claim is more than the lag limit (1000 epochs)
     behind: claim, cursor and row.
  3. *The start.* The row with 1 is stored, synced, before the first cursor row of a store.
     Before the server listens, the watermark is restored from the row. Every stored tombstone goes
     into the recovery epoch, which lies above `P`, every stored cursor and every stored pin (6) and
     is closed at once: the counter starts one above it. Every row at or above `P` comes back as a
     claim and as nothing else, so its device is waited for and not yet known. Cursors without a
     boundary row come from an earlier version: the highest of them becomes `P` and is stored; pins
     have no part in that. Rows that do not decode give nothing, and one `WARN` with their number.
     If more tombstones are stored than (lag limit + margin + 2) × epoch width, `P` is raised to the
     recovery epoch, in the store first, synced, with one `WARN`: every row then lies below it, also
     when its device connects later. The counter then starts the margin higher, so the first claim
     after the start lets all of them go. The margin is `TOPGUN_RECLAMATION_MARGIN_EPOCHS`. A failed
     read or write refuses the start.
  4. *The gate* is active while the durability watermark is above 0 or `P` is above 1.
  5. *Re-admission.* A gated init notes the current epoch for its connection, the lowest of them if
     there are several. An ACK at or above it tracks the device at that epoch, or leaves a higher
     cursor, and admits the connection's pushes; an ACK below it changes nothing, nor does one
     whose noted epoch was pruned meanwhile. Once something was pruned, the ACK of an untracked
     device on a connection that had an OR response without the gate changes nothing either: no claim
     of its own kept the tombstones while it walked. While the gate is active, each entry of a push is
     merged only if its connection still owns its device identity, asked under the key's writer.
  6. *The first add.* Before the server applies an admitted OR add that came over a WebSocket
     connection with a device identity, that device has a claim within the lag limit. If it had none,
     it gets one at the current epoch, a *pin*. It holds the prune and nothing else: the device stays
     unknown to the gate. The device's first accepted ACK puts the claim at its cursor, also where the
     claim was higher; a refused one leaves it. A stored cursor below the claim is not taken back.
     A new pin asks for a prune pass, as every OR remove and the sync paths do, because no other
     trigger may follow the first claim of a process; but only once the adds it came with are
     applied, since the tombstone such a pass takes may be what tells one of them from a new add.
  7. *The row.* Cursor and pin are one row per device in the cursor map, the later replacing the
     other; a pin's value is not 8 bytes long, so a reader of cursors sees none in it. The worker
     keeps the latest row the store refused and offers it again about once a second until it is stored
     or the device is forgotten, pins before cursors, each kind until its first refusal.
- **Why a removed value stays removed:** a value cannot be removed before it was added, so its
  tombstone gets the epoch of its device's claim or a later one, and after a start the recovery epoch,
  above every row. A pass takes only epochs strictly below the lowest claim. So the tombstone stays
  until the device confirms, falls behind the lag limit, or a start finds too many.
- **The bound:** at most the tombstones of 2 × (lag limit + margin) + 3 epochs are held, however
  often the server restarts: about two million at the defaults (margin 0), about 400 MB by an estimate
  of 200 bytes each, outside `TOPGUN_MAX_RAM_MB`. Not in it: tombstones that came by a push, until
  the next start, and a server on which nobody confirms or adds, which prunes nothing.
- **What a refused ACK means:** the server answers nothing. On the open connection the device's own
  writes and the live events go on; its walk pushes are dropped. The next connection is a full
  resync again. A resync is overtaken only if its epoch is closed and every tracked device has
  confirmed a later one, or was forgotten, before its ACK arrives, so progress is expected, not
  assured.
- **Not claimed:**
  - Tombstones that go without a prune: a whole-key remove or an LWW write on an OR key, and the
    deletion of a tenant. Live values go with them, and `P` says nothing. A device that was away and
    still holds such values pushes them back on its next ordinary walk, also when the server has
    nothing left of the key or of the map; for a deleted tenant only once its deny policy is gone.
  - A store restored from before both the add and the remove of a value: a device that has the value
    and never heard of the remove pushes it back, whatever the server still holds of the key.
  - A full resync drops what its device holds beyond its pending ops and the server does not hold.
    Every reloaded device gets one while the gate is active (TODO-739).
  - A device the prune does not wait for: one more than the lag limit behind its last confirmation or
    its pin; one that was away when a start found too many tombstones; an HTTP-only client, a
    published 2.0.x client and a connection whose device binding failed, which have no device
    identity; one whose latest row, pin or cursor, was not on disk when the process ended (milliseconds
    before a `kill -9`, the fsync window of a power loss, the time the store refused rows; a clean stop
    does not wait for the row worker either, TODO-1195); one whose add first arrived by a push, or
    before this version. Its resend can bring its removed value back (`TG-OR-009`): the server is still
    likely to hold the tombstone, but another device's remove or ACK can ask for the pass that takes it
    at any time, and so can the first part of the device's own batch, which is split over partitions,
    while another part is still being applied. An add the server never saw is applied from every one of
    them.
  - Exact protection beyond the lag limit or at a start above the bound: it needs a durable epoch per
    tombstone (TODO-669).
  - A start that raises `P` resyncs every device at about the same time. After a power loss under the
    `batched` fsync policy it also drops acknowledged OR writes, removes included, that the server
    lost and only their device still held.
  - A device that opens a map only after it connected stays pinned until a connection of its ends with
    an ACK. A guest gets a new device identity after a restart, so its old pin stays until the lag
    limit (TODO-1044).
  - An op, or an earlier copy of it on another connection, that is still being applied when its device
    confirms past the remove is not waited for any more. In the process that applied the add its replay
    mark skips it (not under `TOPGUN_NO_AUTH`); otherwise the value is back until the device's next
    walk hands the tombstone back, and for good if the device is reloaded first (TODO-739).
  - A device that never returns holds the prune back until it is more than the lag limit behind;
    expiry by silence is TODO-669, a cursor row below the boundary TODO-581.
  - A bound on the number of devices: every one that adds or confirms has an entry in memory, about 150
    bytes and as much again once it connects, until it falls behind the lag limit, and each ACK and
    prune pass walks them (TODO-669, TODO-1044).
  - Clients that know no `CLIENT_APPLY_ACK` or no `claimedEpoch` are gated at every init once
    something was pruned; safe, and never back to normal until they are upgraded.
  - For cursors without a row: a prune of the earlier version whose allowing cursor never reached the
    store.
  - The op path has no gate (`TG-OR-009`). A device the prune did not wait for adds a value and loses
    the ack; the value is removed and its tombstone pruned. When the device returns, the answer to its
    resend names the value as removed, and until then no walk pushes it (`TG-OR-009` (e), (f)). The
    value comes back where the server cannot name it: its mark is lost (a restart, an eviction,
    another node of a cluster). A 2.0.x client sends no origin, so it never has a mark.
  - Each new device counts from its first add or ACK, so devices that come once and never return keep
    up to the lag limit of tombstones in memory (about a million at the default epoch width).
  - A client that does not send a refused ACK's epoch again stays in full resyncs until the epoch
    moves on or it is started again. The TS client sends it again after every full resync
    (`TG-MRK-002`).
  - The boundary is each node's own.
- **Maintaining code:** `store_boundary_or_hand_back`, `forget_lagging`, `pin`, `highest_epoch`,
  `most_tombstones_waited_for`, the `ConnectionProgress` of a connection with `set_delivered` and
  `reset_delivered`, `DeviceRow`, and `DeviceRows` with `cursor_persist_worker`
  (`tombstone_frontier_impl.rs`); `hold_tombstones_for_adder` (`crdt.rs`); the ownership check of
  `handle_ormap_push_diff` (`sync.rs`);
  `raise_prune_boundary` (`engine_store.rs`, `write_behind.rs`).
- **Enforcing test:** `tombstone_frontier_impl.rs::prune_boundary_tests` —
  `a_restart_keeps_the_boundary_and_licenses_nothing_with_it`,
  `the_boundary_is_one_past_the_highest_epoch_taken`,
  `the_boundary_is_stored_before_the_first_slot_and_again_after_a_refusal`,
  `a_claim_that_arrives_during_the_boundary_write_is_measured_against_it`,
  `no_crash_leaves_a_pruned_slot_above_the_stored_boundary_mem`,
  `no_crash_leaves_a_pruned_slot_above_the_stored_boundary_redb`,
  `the_boundary_passes_the_buffer_and_the_wal`, `a_failed_store_is_not_called_for_the_boundary`,
  `a_pruned_store_without_a_tombstone_is_protected`,
  `the_recovery_epoch_is_above_a_stored_boundary`,
  `restarts_of_a_store_that_never_pruned_refuse_nobody`,
  `cursors_of_an_older_version_give_the_highest_as_boundary`,
  `a_pass_forgets_the_devices_the_gate_refuses_for_their_lag`,
  `rows_come_back_as_claims_and_nothing_else`,
  `a_start_waits_for_the_rows_at_or_above_the_boundary`,
  `the_tombstones_stay_bounded_whatever_the_restarts`,
  `an_add_after_the_last_remove_keeps_the_bound_over_restarts`,
  `a_margin_does_not_shorten_the_wait_for_an_absent_device`, `a_start_reports_rows_it_cannot_read`,
  `a_start_above_the_limit_gives_the_absent_devices_up`, `a_device_that_adds_is_waited_for`,
  `a_device_beyond_the_lag_limit_is_waited_for_again_from_its_next_add`, `the_row_of_a_pin`,
  `a_refused_device_row_is_stored_once_there_is_room`,
  `refused_pins_are_offered_before_refused_cursors`,
  `a_refused_pin_ends_the_round_also_after_a_failed_read`; and
  `a_pass_that_takes_nothing_refuses_no_claim`. `claims_are_counted_without_a_fold`
  (`reclamation_registry.rs`); `a_device_that_adds_is_waited_for` and
  `a_new_pin_wakes_the_prune_after_its_add_is_applied` (`crdt.rs`);
  `a_push_stops_where_its_connection_loses_the_device` (`sync.rs`).
  `sim/tombstone_gc_proof.rs::prune_boundary` —
  `a_refused_device_is_readmitted_by_its_full_resync`,
  `a_first_prune_during_an_unknown_devices_walk_does_not_admit_it`,
  `a_later_gated_init_does_not_make_up_for_an_ungated_one`,
  `an_ack_below_the_resync_epoch_changes_nothing`,
  `two_gated_inits_are_admitted_at_the_lower_epoch`,
  `a_regressed_device_keeps_its_cursor_and_is_admitted`,
  `a_resync_overtaken_by_a_prune_is_refused_and_the_next_one_succeeds`,
  `a_store_that_pruned_gates_without_a_tombstone_in_it`, `a_lone_boundary_locks_nobody_out`,
  `a_forgotten_device_whose_row_stayed_is_resynced`,
  `a_removed_value_stays_removed_across_node_kills` (a node killed at random points of its prune
  passes), `a_displaced_connections_push_changes_nothing`,
  `a_start_above_the_limit_resyncs_the_devices_that_were_away`,
  `a_node_killed_while_the_device_is_away_brings_nothing_back`. `s40_the_prune_boundary_is_a_durable_row_that_never_goes_down`
  (`engine_store_tests.rs`). Integration, real server:
  `tests/integration-rust/or-prune-restart.test.ts` and `or-restart-waits.test.ts`.
  Shown red with: the write-behind store not forwarding the calls; the watermark not restored, or
  the boundary passed as the boot floor; the boundary without the "one past", or the durability
  watermark reported to `end_sweep`; the boundary written after the slots, its error ignored, its
  commit not synced, the call skipped when memory already stands there, or memory raised after the
  call; the gate asking only for the durability watermark; the boundary left out of the recovery
  epoch; every ACK after a gated init admitting, the last init's epoch counting instead of the
  lowest, the ACK after an ungated init tracking; a pass that forgets nobody, or a device at the
  limit; no row before the first cursor, or the cursors winning over the row; a lower value
  overwriting the row; no claims at the start, no pin; a pin left out of the recovery epoch, a row
  below the boundary counted, the recovery epoch left open, a restored device tracked; no limit at the
  start, the old limit without the two epochs, the limit without the epoch width or the margin, the
  claims left out without raising the boundary, the counter without the margin where a start raised the
  boundary or with it at every start, no word about rows that do not decode; a pin that admits, that a
  later add moves, that is set after the ops, that asks for no pass or asks before its add is
  applied, that survives the ACK, or that gives way to an old cursor; a pin stored like a cursor,
  dropped when refused, or hidden behind an older cursor; the refused cursors offered before the
  pins, or all refused rows each time, or all refused pins of devices whose row could not be read
  before; a fold per new claimant or per raise of a claim that is not the minimum, or none where it
  is; the ownership asked once per push; the highest number taken as a boundary.
- **Violation consequence:** a device that was away while a value was removed and its tombstone
  pruned brings the value back for everyone, after a restart or without one; or a refused device never
  comes back; or tombstones grow without bound.
- **Discovered by:** TODO-1182, TODO-1160.
- **Status:** decided, **enforced**; the residues above are stated, not prevented.

### TG-MRK-001: The OR-Map Merkle leaf hash is set-canonical (order-independent)

- **Scope:** `merkle_leaf_hash` (`map_data_store.rs`), mirrored bit-identically by the TS client's
  `hashORMapLeaf` (`packages/core/src/ORMapMerkle.ts`) — the granularity is a cross-language
  protocol contract. The core-rust `ORMap::hash_entry` (`packages/core-rust/src/or_map.rs`) is a
  **partial** mirror: it computes the same leaf restricted to an empty tombstone set, because that
  type carries no per-key tombstone attribution. It is on no sync path; completing or removing it
  is tracked in TODO-726.
- **Statement:** two OR-Map states with the same tag/tombstone SETS hash identically regardless
  of insertion order (tags and tombstones sorted by Unicode code point before hashing; values,
  timestamps and TTL never contribute). A slot with no live tags and no tombstones has no leaf.
  For a given key, the leaf encoding is injective only because a stored tag is non-empty and
  contains neither `|` nor `#`; node-id construction and server ingest enforce it. A slot or a
  device replica that held such a tag before the rule is outside this note (tracker TODO-737).
- **Maintaining code:** the sort and the empty-slot early return in `merkle_leaf_hash`; the
  code-point sort in `hashORMapLeaf`, and the presence rule in `ORMapMerkleTree.update`.
- **Enforcing test:** Rust arm `or_leaf_hash_matches_oracle_and_ignores_input_order` and `empty_or_slot_yields_no_leaf` (`map_data_store.rs`); tag-admissibility arms `or_op_with_an_inadmissible_tag_is_refused_before_the_batch_applies` and `a_stored_inadmissible_tag_stays_removable` (`service/domain/crdt.rs`), `a_push_loses_only_the_entry_with_an_inadmissible_tag`, `a_push_is_cut_while_its_tags_are_judged` and `both_or_ingest_paths_refuse_the_same_tags` (`service/domain/sync.rs`); TS arm `hashORMapLeaf is independent of tag and tombstone input order` (`packages/core/src/__tests__/merkle-vectors.test.ts`).
  The proptest shuffles the input order of `records` and of `tombstones` and asserts an equal hash,
  and pins the streamed hash to the joined-string formula it replaced. Both languages are pinned to
  one golden vector file (`packages/core-rust/tests/fixtures/merkle_vectors.json`) by
  `merkle_vectors_or_leaf_cases_match_canonical_leaf` and the TS vector suite, including a case
  whose code-point order differs from its UTF-16 code-unit order.
  Supporting arms for tag admissibility: `hlc_rejects_a_node_id_with_a_leaf_separator`
  (`packages/core-rust/src/hlc.rs`) for the Rust node-id rule; the simulation test
  `inadmissible_or_tag_is_refused_on_both_sides_of_a_partition` (`sim/cluster.rs`) for refusal
  under a network partition; in TS, `should reject node ID containing a pipe` and
  `should reject node ID containing a hash sign` (`packages/core/src/__tests__/HLC.test.ts`) and
  `should throw when nodeId contains a Merkle-leaf separator`
  (`packages/client/src/__tests__/TopGunClient.test.ts`).
- **Violation consequence:** false Merkle mismatches → sync storms, or false matches → silent
  divergence; breaks the SPEC-349 semantic-set recovery warrant.
- **Discovered by:** extraction pilot audit; load-bearing for SPEC-346/349 (the /xask
  Merkle-ordering caveat was refuted BY this sort — the sort itself deserves a test).
- **Status:** decided, **enforced** (Rust and TS arms).

### TG-MRK-002: Client and server Merkle roots are comparable, and equal OR roots imply the client holds the covered tombstones

- **Scope:** `RecordValue::OrMap` slots whose stored tags are all admissible (non-empty, no `|`,
  no `#`; `TG-MRK-001`), and LWW records, on the client-facing sync responses `SYNC_RESP_ROOT`,
  `SYNC_RESP_BUCKETS`, `ORMAP_SYNC_RESP_ROOT`, `ORMAP_SYNC_RESP_BUCKETS` and `ORMAP_SYNC_RESP_LEAF`,
  on the durable path and on the in-memory fallback. **Excluded:** legacy
  `RecordValue::OrTombstones` slots; `OrMap` slots that hold a tag stored before the admissibility
  rule that contains `|` or `#` (known gap, tracker TODO-737); routed-mode responses (paths with a
  3-digit partition prefix), which keep their per-partition shape; `ORMAP_DIFF_RESPONSE`, which is
  not session-served (tracker TODO-729). The LWW half claims comparable SHAPE only: a client holding
  a locally removed LWW key, or — for a write whose acknowledgement carried no server stamp (a
  replayed operation, a server without `OP_ACK.stamps`, HTTP `/sync`) — a timestamp newer than the
  server's re-stamp, does not reach equal roots (tracker TODO-736; no soundness effect, LWW
  responses carry no epoch). A write acknowledged with its stamp is held under that stamp
  (`TG-LWW-002`).
- **Statement:** every root and bucket reported to a client is the root or bucket of ONE trie per
  (map, kind) over all keys of that kind — depth 3, path = lowercase 8-hex `fnv1a(key)`, node hash =
  `combine_hashes` of its children — the same construction the TS client builds; a server bucket map
  never carries a child whose hash is 0. Per-partition trees remain the write-path structure. The OR
  leaf is canonical (`TG-MRK-001`): no leaf iff the key has no live tag and no per-key tombstone,
  otherwise a hash over the key, its sorted live tags and its sorted per-key tombstones. A key is in
  the client OR tree iff it holds a live record or an attributed tombstone, and the tombstones the
  client attributes to a key are the server's per-key set plus its own pending removes, replaced on
  every leaf or diff entry and cleared down to the pending removes when the server reports the key
  absent. Equal OR roots therefore imply, for every key whose server slot is an `OrMap` with
  admissible tags, that the client holds every tombstone of the server snapshot the round descends
  by (up to FNV-32 collision), and the client confirms the conveyed covering epoch on equal roots.
  For a given key, the leaf encoding is injective because no stored tag is empty or contains `|` or
  `#`; ingest and node-id construction enforce it (see TG-MRK-001's note). The "for a given key" is
  required: a key containing `|` is ambiguous ACROSS keys — key `a` with tags {b, c} encodes like
  key `a|b` with tag {c} — which hides no tombstone, since the text after the single `#` is
  identical. **Known gap:** legacy `OrTombstones` slots have no leaf, so equal roots do not imply the
  client holds their tags; harmless because they are never epoch-stamped; tracker TODO-559.
  `ac2_untouched_legacy_ortombstones_never_prune_eligible` is the test that keeps the gap harmless.
- **Statement (epoch vs snapshot):** every covering epoch conveyed or marked delivered in an OR sync
  round — root, bucket and leaf, durable path and fallback — is ≤ the round epoch fixed at that
  round's `ORMapSyncInit`, and a root served from a session is ≤ that session's build epoch. Every
  `ORMapSyncInit` builds a fresh session, as an LWW `SyncInit` does, so a root lacks nothing its
  connection was sent as an event before the init, and the delivered cursor advances
  at least once per epoch advance; a bucket request never rebuilds, so a walk keeps its snapshot. A
  continuation request on a connection with no open round conveys no epoch and delivers nothing.
  `ORMAP_PUSH_DIFF` conveys no covering epoch and marks nothing delivered. **Precondition:** OR sync
  rounds on one (map, connection) do not overlap: no second ORMapSyncInit for a map is sent while
  that map's walk on the same connection is in flight (first-party TS client: one init per OR-Map and
  connection, at admission (`SyncEngine.startMerkleSync` on `!wasAuthenticated`) or when the map is
  opened (`SyncEngine.registerMap`), `TG-SYNC-006` (a), and again only when the server named the
  init as failed, so that no walk of it began; soak tracker: serial). **Known
  limit:** a client that overlaps rounds can have an old walk's leaf replies confirm the newer
  round's epoch; tracker TODO-730.
- **Statement (drained walk):** a client confirms a map's covering epoch only when the walk that
  conveyed it has drained, and then the minimum its root and its leaves conveyed; a leaf response
  never omits a key whose read failed. The confirm sites pass only an epoch taken from a sync
  response; this depends on server events carrying no epoch. **Premises of the walk generation:**
  (1) the generation is raised on every sync init AND at the moment the connection is lost or reset
  (`SyncEngine.handleConnectionLost`, which `resetConnection()` runs too →
  `ORMapSyncHandler.onConnectionLost`; `ClusterClient.forceReconnect()` reports the loss of its
  connections as any provider does), and every handler
  reads it at entry and again after each await that precedes a request, a count change, a push or
  a confirm; the entries of a response are merged, and every storage entry they change is named to
  the storage, in one step before the first await, so a response resumed under a changed generation
  has nothing left to apply, a snapshot served before the loss cannot be written over a map the next
  connection has replaced by a full resync, and no change is left that storage does not know of; it
  sends, counts and confirms nothing on the next connection, and the sync start (`SyncEngine.startMerkleSync`) checks the engine's
  connection generation after each await, so it sends no sync init on a connection it did not
  start on; (2) a handler is entered synchronously when its frame arrives. A
  server-sent `BATCH` would break (2): `SyncEngine.handleBatch` awaits each inner message, so a
  later frame of the batch could enter after the connection changed. The Rust server sends no
  outbound `BATCH` today. A walk whose handling failed, whose
  root or one of whose leaves conveyed no epoch, or one of whose requests is never answered,
  confirms nothing (fail closed). An epoch reported while the map loads, is being reset or owes a
  storage entry (`TG-SYNC-004` (g)) waits, the highest of them, and is confirmed once nothing is owed;
  a lost connection and a full resync drop it. **An OR-Map's sync init** is sent once per connection,
  at admission or, for a map opened later, when the map is opened; in both cases
  after the held-map snapshot is taken or has failed, once the read of the stored ops has answered or
  failed (a full resync must know the pending ones, or it drops the tombstone that keeps an add of
  theirs removed) and once the map's load has ended, each map for itself; a map whose load never ends
  is not synced, nor is any OR-Map while that read has not ended, and the device then confirms no
  epoch. A map opened after the snapshot joins the held maps with coverage 0 before its init goes
  out, so no epoch is confirmed until its walk has drained too; one confirmed before stands, because
  such a map is new and empty. The held maps of a lost connection are not used on the next. A storage
  that does not open ends that read as a failed one (`TG-SYNC-004` (f)): the
  OR-Maps are synced and shown, but nothing is stored, so the device confirms no epoch then either;
  while the open runs, the read has not ended. **A full
  resync** drops what the map held before that init, in memory and on disk, and keeps what came after
  it and every pending op: the server answers from a snapshot no older than the init, so whatever is
  acknowledged or pushed to the client after the init may be missing from it, and no later walk of
  the connection brings it. It takes no op out of the op log and deletes no op row. **Reload limit:** a reloaded device claims epoch 0 (its confirmed
  epoch is not persisted), so under active protection it is answered with a full resync, not the
  in-sync branch; tracker TODO-739. The ACK that ends the resync admits the device again
  (`TG-OR-010`).
- **Statement (what a walk hands back):** in an ordinary walk the TS client pushes every key with a
  live, unexpired record that the server lacks, unless the op of the record has no answer yet
  (`TG-OR-009` (f)): all keys below a child the server does not list, at any depth; all keys of a
  leaf's path the leaf does not list; and all keys of the map when the server's root is 0. A key
  a leaf lists goes, whole, only if the client holds a live record or an attributed tombstone of it
  that the leaf does not list. If there is no such key and the leaf changed nothing on the device, all
  keys it lists go, with their tombstones: the walk came to a leaf that is the same on both sides, so
  the server's index may lack what its memory has (`TG-OR-009`). A 2.x client pushes every key a leaf
  lists. One response gives at most one push, in bounded messages, after what
  it brought is stored and only while its connection is the same. A key without a record to push goes
  only if the server serves live a tag this client holds as a tombstone. A record
  whose TTL has passed is never pushed: the server would stamp it anew and show it to everyone for
  its whole TTL. A full resync pushes nothing: what the device holds beside the snapshot is a pending
  op, which goes as an op, or came from the server.
- **Statement (a root of 0):** it is followed by no request, in an ordinary walk and in a full resync
  alike, because the server answers a request for an empty tree with no message. The server then
  holds no tombstone the device could lack (legacy `OrTombstones` slots excepted, as above), so the
  epoch the root conveys is confirmed, unless the map still owes storage an entry. A full resync
  forgets the epoch the device sent last, before it drops anything: an ACK that was lost or refused
  is sent again with the same epoch.
- **Not claimed (the repair):** a store restored from before both the add and the remove of a value.
  A device that has the value and never heard of the remove hands it back, see `TG-OR-009`. Nor is
  the repair guaranteed: a device answered with a full resync drops what only it holds
  (`TG-OR-010`), and every reloaded device is while tombstones are protected (TODO-739). A record
  the server refuses, by its policy (`TG-AUTHZ-004`), for its tag (`TG-MRK-001`) or for the size of its
  slot (`TG-WB-012`), stays on its device and is pushed at every sync, beside the other keys of its
  leaf, which are stored; the device is not told (TODO-744). The same for a refused remove: the value
  stays hidden there and live for everyone else, until the policy allows the remove. A walk without a
  leaf confirms no epoch, and such a record can be the only difference: the device then holds the
  prune back until it is more than 1000 epochs behind, inside the bound of `TG-OR-010`, is answered
  with a full resync and drops the record (TODO-1193). A
  very large map may take several syncs: the server gives a message a bounded time (5 s by default),
  and what it did not store in it waits for the next connection (TODO-981); entries refused each time
  can use up that time before the same place again. A push cut while its tags
  are judged has merged nothing, and counts and logs none of the tags refused until then. It can be
  cut there after each entry whose slot had to be read, that is one with an inadmissible tag.
- **Maintaining code:** the flat session build in `durable_merkle.rs` (`build_session`, one trie per
  map and kind inside `MerkleSession`, `map_data_store.rs`); the on-demand flat fold of the
  in-memory fallback (`MerkleSyncManager::aggregate_lww_root_hash` / `aggregate_ormap_root_hash` /
  `aggregate_lww_buckets` / `aggregate_ormap_buckets`, `merkle_sync.rs`); in `sync.rs`, the session
  registry's per-(map, connection) round epoch (`round_epoch` / `set_round_epoch`) and per-session
  `epoch_at_build`, the forced build in `handle_ormap_sync_init`, the cap applied by
  `covering_epoch` to every continuation response of `handle_ormap_merkle_req_bucket`, and the leaf
  loops returning an error when a `store.get` fails; tag admissibility (`or_tag_refusal` /
  `admit_or_tags`, `crdt.rs`, and HLC node-id validation). Client: the per-map walk state and
  generation in `ORMapSyncHandler` (`packages/client/src/sync/ORMapSyncHandler.ts`: `enterWalk`,
  `countRequest`, `foldLeafEpoch`, `leaveWalk`), the per-key tombstone attribution it mirrors and
  persists, and `ORMapMerkleTree` / `hashORMapLeaf` (`packages/core/src`).
- **Enforcing test:** Rust, flat shape — `session_reports_flat_trie_root_and_buckets_for_vectors`
  (`storage/durable_merkle.rs`), `aggregate_roots_and_buckets_equal_flat_trie_for_vectors`
  (`storage/merkle_sync.rs`), both pinned to the golden vector file
  `packages/core-rust/tests/fixtures/merkle_vectors.json`, and the simulation test
  `sync_root_is_the_flat_trie_root_across_partition_and_heal` (`sim/cluster.rs`).
  Rust, epoch vs snapshot (`service/domain/sync.rs`) —
  `ormap_sync_init_epoch_never_postdates_cached_session`,
  `repeated_ormap_sync_init_advances_delivered_per_epoch_advance`,
  `a_second_or_sync_init_is_answered_from_a_fresh_snapshot`,
  `ormap_push_diff_neither_conveys_nor_delivers_an_epoch`,
  `ormap_leaf_request_fails_when_a_key_cannot_be_read`, and the simulation test
  `partial_walk_never_confirms_a_tombstone_in_a_skipped_subtree` (`sim/tombstone_gc_proof.rs`).
  Rust, known gap — `ac2_untouched_legacy_ortombstones_never_prune_eligible`
  (`tombstone_frontier_impl.rs`). Rust, tag admissibility —
  `hlc_rejects_a_node_id_with_a_leaf_separator` (`packages/core-rust/src/hlc.rs`),
  `or_op_with_an_inadmissible_tag_is_refused_before_the_batch_applies` and
  `a_stored_inadmissible_tag_stays_removable` (`service/domain/crdt.rs`),
  `a_push_loses_only_the_entry_with_an_inadmissible_tag` (`service/domain/sync.rs`).
  Integration, real server (`tests/integration-rust/merkle-comparability.test.ts`) —
  `R3a: converged client reconnect takes the in-sync branch for LWW and OR`,
  `R3b: fresh device after a full walk reconnects in sync`,
  `R3c: attribution restored from its buckets yields the server's root`,
  `R11: the covering epoch is acknowledged only after the walk has drained`; and, under
  `Integration: OR-Map push scoping during a forced-divergence walk`,
  `the pushed entry for key B carries no tag that was removed from key A` and
  `the pushed entry for key B carries the tag that was removed from key B`.
  TS, drained walk (`packages/client/src/sync/__tests__/ORMapWalkDrain.test.ts`, describe
  `ORMapSyncHandler confirms a covering epoch only for a drained walk`) —
  `does not confirm after the first of two leaves, and confirms once after the leaf that carries the missing tombstone`,
  `confirms the lowest epoch its leaves conveyed, once`,
  `confirms nothing when one of its leaves conveyed no epoch`,
  `confirms nothing for a walk cut short by a new sync init, and a late leaf of it is applied without confirming`,
  `confirms nothing when the handling of one of its leaves failed`,
  `confirms nothing while one of its requests is never answered`,
  `still confirms at once on equal roots, once on a one-leaf walk, and once when a full-resync walk drains`,
  `a leaf of an earlier walk that finishes during the next walk neither confirms nor shortens that walk`,
  `confirms at the end of a bucket response when that is the last response of the walk to finish`,
  `confirms nothing when the handling of a bucket response failed`,
  `counts the epoch of the root that opened the walk: a lower one is what is confirmed, a missing one confirms nothing`,
  `a full-resync root still discarding local state when the connection is lost opens no walk on the next connection`,
  `a zero root still clearing stale attribution when the connection is lost opens no walk on the next connection`,
  `a response still being applied when the connection is lost sends and confirms nothing afterwards`,
  `a leaf still being stored when the connection is lost leaves nothing in a map the next connection has replaced`,
  `a diff response still being stored when the connection is lost pushes and confirms nothing`;
  and in `packages/client/src/__tests__/SyncEngine.test.ts`,
  `a sync start still enumerating held maps when the connection is lost sends no sync init afterwards`.
  TS, a map opened late (`packages/client/src/__tests__/openMapSync.test.ts`, describe
  `the confirmed epoch and an OR-Map opened late`; shown red with an init that goes out without its
  map in the held ones, with the epoch of the map that drained last instead of the lowest, and with an
  epoch confirmed before the walk has drained).
  TS, the waiting epoch, the init and the full resync
  (`packages/client/src/__tests__/orMapStoredState.test.ts`, describes
  `the covering epoch of a map that owes`, `the sync init and the full resync` and
  `what a full resync keeps`; shown red with a walk that counts only its own writes (M4), with an
  init sent before the load ended (M5b) or before the held-map snapshot (M5e), with a reset that does
  not look at the values it removes (M5d), with a note begun at the root (M6a) or without a handed-over
  init (M6d)), the model of `TG-SYNC-004` (g), and `ORMap.retain`
  (`packages/core/src/__tests__/ORMap.retain.test.ts`).
  TS, per-key tombstones (`packages/client/src/sync/__tests__/ORMapKeyTombstones.test.ts`) — under
  `pushORMapDiff`: `the entry for key B carries no tag that was removed from key A` and
  `the entry for key B carries the tag that was removed from key B`; under
  `equal roots require the same per-key tombstones`:
  `a client whose key lacks a tag the server leaf includes does not take the equal-roots confirm path`;
  every test of the describe `server absence clears the attribution down to the pending removes`;
  every test of the describe `a remove the server lost is handed back to it for the key it belongs to`,
  with its real-server counterpart `tests/integration-rust/lost-remove-heal.test.ts` (describe
  `Integration: a server that lost an acknowledged OR-Map remove`).
  TS, what a walk hands back and a root of 0
  (`packages/client/src/sync/__tests__/ORMapWalkRepair.test.ts`, every test), with its real-server
  counterparts `tests/integration-rust/or-walk-repair.test.ts` and, in
  `tests/integration-rust/or-prune-restart.test.ts`,
  `a device that was away brings no key back that the server has forgotten`. Shown red with: only
  the keys directly in a child's leaf pushed, only the keys a leaf lists, nothing on a root of 0,
  a push per child, an expired record pushed, a push in a full resync, a push or a confirm after the connection was lost, a
  request on a root of 0, and the last sent epoch kept over a full resync.
- **Violation consequence:** a mismatch between roots that should be equal ⇒ a full walk on every
  sync, O(keys × tombstones) rewrites. A false match ⇒ a covering epoch confirmed without its
  tombstones ⇒ a prune drops a tombstone that client never applied, and the removed value can be
  resurrected.
- **Discovered by:** SPEC-378 (client and server roots were never comparable once the non-linear
  `combine_hashes` replaced the summed aggregate); landed as SPEC-378a (canonical leaf and client
  attribution), SPEC-379 (tag admissibility) and SPEC-378b (flat shape, epoch vs snapshot, drained
  walk).
- **Status:** decided, **enforced** (Rust, TS and integration arms).

### TG-SYNC-001: At most one terminal verdict per op per exchange, exactly one when the exchange acks

- **Scope:** one client→server operation exchange on either transport — a WebSocket `OP_BATCH`
  and the `OP_REJECTED` / `OP_ACK` / `ERROR` frames it produces
  (`network/handlers/websocket.rs`), and the HTTP `/sync` request and its
  `{ ack, errors[] }` response body (`network/handlers/http_sync.rs`).
- **Statement:**
  (a) No op is ever both covered by an `OP_ACK` and named in an `OP_REJECTED`. (b) If the exchange
  ends in an `OP_ACK`, every id-bearing op of the batch has exactly one verdict: covered by the ack
  (`results` when present, else every id-bearing op of the answered batch) or named in an
  `OP_REJECTED`. (b') If the exchange ends with `OP_REJECTED` frames and no ack, every id-bearing
  op is named in exactly one of them. (c) If the exchange ends in an `ERROR` frame, only the
  already-emitted `OP_REJECTED` verdicts exist; no op may be marked synced client-side; every
  un-named op remains pending and is re-sent. A Permanent-failed sub-batch applied nothing
  (TG-SYNC-003), but an accepted op may have been applied: an accepted **OR add** re-applied
  changes nothing while its tag is live or tombstoned (TG-OR-009); an accepted **LWW** op
  re-applied rewrites the key under a fresh server stamp and can undo a newer write another device
  made meanwhile, and a re-applied REMOVE deletes a newer value. While the server runs, an op with
  an origin and a decimal id from an authenticated client is not re-applied: its re-send is a
  replay, acknowledged and not applied again (`TG-SYNC-005`); after a restart that holds only below
  a re-reported floor, and an op applied before the restart and never acknowledged is applied again
  (tracker TODO-1069).
  (d) `OP_REJECTED{permanent: true}` is terminal across exchanges: the client never re-sends that op.
- **Stated residue — id-less ops are outside (b)/(b') by construction,** because the clauses say
  "id-bearing": an id-less op cannot be named; a non-SDK client whose id-less op is permanently
  refused keeps today's behaviour (anonymous `ERROR`, op re-sent). Tracked as **TODO-665 item 5**.
  The SDK always assigns ids (`SyncEngine.ts`), so every op this codebase emits is covered and the
  status below is honest rather than aspirational.
- **Maintaining code:** the per-operation verdict fold and its frame shaping
  (`network/handlers/websocket.rs`), the same fold mapped onto the HTTP response body
  (`network/handlers/http_sync.rs`), the exhaustive permanence classification the fold branches on
  (`service/operation.rs` — `disposition`, `wire_code`, `error_kind`), and the client-side
  retirement queue (`packages/client/src/SyncEngine.ts`). Citations are kept line-number-free on
  purpose, per `TG-OR-004`.
- **Clause (d) is enforced client-side, not by the Rust fns cited below,** and the gate does not
  check it: terminality *across* exchanges cannot be observed inside the single server-side exchange
  those fns drive. It is covered by the `packages/client` unit test
  `a later OP_ACK covering a refused op neither resurrects it nor reports it synced`
  (`packages/client/src/__tests__/SyncEngine.test.ts`), which delivers an `OP_ACK` covering an
  already-retired op id and asserts the op is still reported `'rejected'`. `check-invariants.sh`
  greps only `packages/server-rust/src` and `packages/server-rust/benches`, so a client citation
  cannot live in the field below.
- **Enforcing test:** `op_batch_every_op_gets_exactly_one_terminal_verdict` (clauses a and b),
  `op_batch_all_refused_emits_rejections_and_no_ack` (clause b') and
  `op_batch_transient_mid_fallback_emits_no_ack` (clause c), all in `websocket.rs`'s test module;
  the HTTP siblings are `http_sync_mixed_batch_names_the_refused_op_and_acks_the_rest`,
  `http_sync_all_refused_names_every_op_and_sends_no_ack` and
  `http_sync_transient_reports_context_less_error_and_no_ack` in `http_sync.rs`. Clause b'
  beside accepted ops: `a_partial_ack_is_sent_when_no_accepted_id_is_decimal` (`websocket.rs`)
  and `http_sync_partial_ack_is_sent_when_no_accepted_id_is_decimal` (`http_sync.rs`), each Shown
  red on the tree that withheld the partial acknowledgement when no accepted id was decimal.
  Clauses a, b, b' and c over generated batches:
  `op_batch_verdicts_match_a_per_op_model_for_generated_batches` (`websocket.rs`, generated, fixed
  seed; Shown red on the tree that acknowledges an unrefused batch by its largest decimal id
  instead of its last id, and on the tree that sends a partial acknowledgement before a transient
  `ERROR`), with its pinned examples
  `a_results_less_ack_names_the_batch_s_last_id_not_its_largest` (Shown red on the tree that
  acknowledges an unrefused batch by its largest decimal id) and
  `a_transient_failure_beside_a_partly_refused_sub_batch_acknowledges_nothing` (Shown red on the
  tree that sends a partial acknowledgement before a transient `ERROR`);
  `http_sync_verdicts_match_a_per_op_model_for_generated_batches` (`http_sync.rs`, generated,
  fixed seed; Shown red on the tree that acknowledges an unrefused batch by its largest decimal id
  instead of its last id, and on the tree that sets a partial acknowledgement beside a transient
  error), with its pinned examples
  `http_sync_a_results_less_ack_names_the_batch_s_last_id_not_its_largest` (Shown red on the
  tree that acknowledges an unrefused batch by its largest decimal id) and
  `http_sync_a_transient_failure_beside_a_partly_refused_batch_acknowledges_nothing` (Shown red
  on the tree that sets a partial acknowledgement beside a transient error).
- **Violation consequence:** an op with **no** verdict wedges the client — it is neither retired nor
  acked, so it is re-sent on every flush and blocks the queue behind it, which is exactly the defect
  this row was written for. An op with **two** verdicts is worse: the client is told the same write
  was both taken and refused, and which one it believes is a race.
- **Discovered by:** the per-op rejection work resolving TODO-662; witnessed end-to-end by
  `tests/integration-rust/rejected-op-refusal.test.ts`.
- **Status:** decided, **enforced** (clause (d) client-side, as stated above).

### TG-SYNC-002: A refusal is never re-described as an acceptance

- **Scope:** the outbound frame sequence of one WebSocket operation exchange
  (`network/handlers/websocket.rs`), and the `{ ack, errors[] }` pair of one HTTP `/sync` response
  (`network/handlers/http_sync.rs`).
- **Statement:** for a given `opId`, the `OP_REJECTED` set and the `OP_ACK` acceptance coverage are
  disjoint, and the `OP_REJECTED` frame precedes the `OP_ACK` on the connection's outbound channel.
- **Maintaining code:** the fold that emits every refusal before shaping the ack, and the ack
  builder that carries `results` naming only accepted ops (`network/handlers/websocket.rs`);
  the HTTP handler emits the errors alongside an ack built from the same accepted set
  (`network/handlers/http_sync.rs`).
- **Enforcing test:** `op_rejected_precedes_ack_and_ack_excludes_refused_op`, with
  `transient_mid_fallback_yields_429_after_earlier_rejections` and
  `fallback_redispatches_in_original_order` covering the ordering under the fallback path — all in
  `websocket.rs`'s test module. Over generated batches, the rejections' order before the ack and
  their disjointness from what a client applying its accept rule marks synced:
  `op_batch_verdicts_match_a_per_op_model_for_generated_batches` (`websocket.rs`, generated, fixed
  seed) and, for disjointness, `http_sync_verdicts_match_a_per_op_model_for_generated_batches`
  (`http_sync.rs`, generated, fixed seed); each Shown red on the trees named for it under
  TG-SYNC-001 and TG-SYNC-003.
- **Violation consequence:** the client sees the ack first, marks the op synced, and the refusal
  that follows contradicts a state the application has already rendered. Ordering is what lets the
  client treat a refusal as terminal without re-checking every ack against it.
- **Discovered by:** the per-op rejection work resolving TODO-662.
- **Status:** decided, **enforced**.

### TG-SYNC-003: A sub-batch that fails with a Permanent disposition has applied nothing

- **Scope:** one dispatch of an operation sub-batch through the service pipeline, from the
  middleware stack down to `crdt.rs`'s `handle_op_batch`.
- **Statement:** when a sub-batch dispatch returns an error whose disposition is Permanent, no
  operation of that sub-batch was applied. This is what the per-op singleton re-dispatch relies on:
  if a Permanent failure could occur *after* some ops were applied, the fallback would apply them a
  second time.
- **Maintaining code:** the basis is layer-by-layer, in stack order. `MetricsLayer` only observes: it
  records the outcome and returns the inner result unchanged, so it raises no error of its own and
  applies nothing. `LoadShedLayer` fails with `Overloaded` before the inner future is built at all.
  `TimeoutLayer` may fail *after* the inner future has started — it drops that future mid-flight, so a
  sub-batch under it can already have applied operations — which is safe for this row because
  `Timeout` is `Transient`, and a Transient failure enters no singleton fallback at all.
  `AuthorizationLayer` builds the inner future before the RBAC decision — the reserved-map refusal
  returns `Forbidden` before any future exists — but fails before that future is ever *polled*: the
  Deny arm returns `Forbidden` and drops it un-awaited, and nothing has been
  applied because `Arc<CrdtService>::call` does all of its work inside the boxed future it returns —
  since `Forbidden` is Permanent, this row's guarantee on the Authorization path rests on exactly
  that property. The Router dispatches to the domain service, where the rest of this bullet takes
  over; `handle_op_batch` raises every Permanent variant in
  its validate loops *before* its apply loops; `apply_single_op` and `broadcast_event` return only
  `Internal`, which is Transient. A future Permanent error raised mid-apply breaks this row, and
  this row is what a reviewer trips over.
- **Enforcing test:** `permanent_subbatch_failure_applied_nothing_before_fallback` and its
  `permanent_subbatch_failure_applied_nothing_before_fallback_schema_case` companion — journal-count
  assertions over the two Permanent classes that reach the apply layer — plus
  `transient_subbatch_yields_429_error_and_no_fallback`, which pins that a Transient failure enters
  no fallback at all; all in `websocket.rs`'s test module. Over generated batches, the journal and
  the store hold exactly the ops the per-op model applies, each once and in batch order per
  partition: `op_batch_verdicts_match_a_per_op_model_for_generated_batches` (`websocket.rs`,
  generated, fixed seed; Shown red on the tree that validates a sub-batch's last op against its
  schema only just before applying it), with its pinned example
  `a_schema_refusal_last_in_its_sub_batch_applies_the_ops_before_it_once` (Shown red on the same
  tree).
- **Violation consequence:** double-apply on the fallback path. An OR add re-applied changes
  nothing while its tag is live or tombstoned (TG-OR-009), but an LWW op re-applied rewrites the
  key under a fresh server stamp and can undo a newer write another device made meanwhile, and a
  re-applied REMOVE deletes a newer value — silent divergence, discovered long after the write.
  `TG-SYNC-005` turns such a re-application of an op with an origin and a decimal id from an
  authenticated client into an acknowledged replay while the server runs; across a restart the
  residue stays (an op applied before it and never acknowledged is applied again; tracker
  TODO-1069).
- **Discovered by:** the per-op rejection work resolving TODO-662; it is the precondition R5's
  singleton re-dispatch is only safe under.
- **Status:** decided, **enforced**.

### TG-SYNC-004: An OP_ACK is a verdict only on operations of a batch the receiving client sent

- **Scope:** every outbound frame of a client connection (`network/handlers/websocket.rs`), the
  `OperationResponse` type a domain service answers a dispatched message with
  (`service/operation.rs`), and the client's acknowledgement handler
  (`packages/client/src/SyncEngine.ts`).
- **Statement:**
  (a) *Server.* An `OP_ACK` is emitted only in answer to a message that carries operations — a
  `CLIENT_OP`, or an `OP_BATCH` with at least one op, top-level or inside a `BATCH` envelope — and
  its `lastId` and `results` derive only from op ids of that message. Nothing else is answered with
  one: not a push diff, not an unsubscribe, not an empty batch, which get no frame at all.
  (b) *Client.* An ack that carries `results` names the accepted ops itself and needs nothing more
  (TG-SYNC-001, TG-SYNC-002); an empty `results` names none, so it accepts nothing and is never
  read as an ack without `results`. An ack without `results` is applied only if its `lastId` is, by
  exact string equality, the last id of a batch the client sent — and, on a connection provider
  that declares the WebSocket transport, only if it also carries `achievedLevel`. A provider that
  declares HTTP, or declares no transport, is decided by the match alone, because a results-less
  HTTP acknowledgement never carries a level. An applied ack retires only ops of that batch — when
  several sent batches share a last id, only the ops present in every one of them — never a
  numeric prefix and never "everything pending". An ack that is not applied is not a verdict on
  the op log at all: no op is marked synced, no durable row is deleted, and the matched record is
  kept. (c) *Client.* A sent-batch record is given up only when its last op can no longer be sent
  again. A record always contains its own key; members other than the key are removed only when
  they can no longer be sent or a newer record holds them, which narrows what an ack retires and
  never widens it; there is no eviction. A later, wider batch ending in the same op is intersected
  with the earlier record instead of being recorded afresh, so a late ack of the earlier batch
  cannot retire an op that batch never carried. (d) *Client.* An applied ack deletes the op-log rows
  of exactly the ops in this engine's op log that it flips to synced, and no other row: not an id it
  names that the op log does not hold, not a refused op, not an id below or between, so not a row of
  another tab, a row not loaded yet or a write still committing. A row id with a held verdict
  (accepted, permanently refused, dropped by `drop-oldest`) leaves the retiring set only when the
  adapter call that deleted its row has resolved; a delete that fails is retried, with no new ack
  needed, until it succeeds or the engine closes, and `close()` makes one last attempt.
  (e) *Client.* Every op row carries `opOrigin`, 32 lowercase hex characters naming the engine that
  wrote the row (16 bytes of `crypto.getRandomValues`; without that source the engine has no origin
  and its rows carry none), and an op is sent with the origin of its row, never the sending
  engine's. For each origin it minted the engine reports a floor in a floors frame, an `OP_BATCH`
  with no ops and an `opOriginFloors` map (over HTTP, `opOriginFloors` on the request body), at the
  first admission of every socket and, while authenticated, within a second of a rise (otherwise at
  the next admission): every op whose row carries that origin and whose id is a decimal id below the
  floor was accepted by the server on an ack this engine received. An issued id settles only when an
  ack of this engine flipped its op and the adapter call that deleted its row resolved; a refused or
  dropped id never settles, and retiring an op of the current origin that way replaces the origin,
  as does a rejected commit of a row of the current origin. While a commit of an origin
  is unreturned its floor is at most `M₀ + 1`, `M₀` the largest id issued to the engine before the
  oldest such commit started; a commit that rejects freezes its origin's floor for the engine's
  life, because the adapter may have written the row all the same. Origins of loaded rows are never
  reported, at most 64 own origins are tracked, and a reported floor never decreases. The server reads both fields (`TG-SYNC-005`); this
  meaning is fixed for every client that sends it.
  (f) *Client.* The stored ops of an engine are kept, ordered and sent. *Load:* the engine opens its
  storage in its constructor, before any other call to it, and reads the stored ops once it is open.
  That one read adds to the op log and removes nothing from it. A row whose `opOrigin` this engine
  minted (however many origins ago), whose id the op log holds or whose id waits for its row's
  delete is skipped: its op is in memory, is about to be put there by its own `recordOperation`, or
  was retired. Every other row goes before the first op of this session with a larger row id; one
  whose id cannot be compared goes first. *Send:* no op is sent, on any path, before that read has
  answered or failed, because the server orders writes by arrival (`TG-KEY-001`) and an op of this
  session sent before an older one of its key would lose to it on every device. A read that rejects
  is one `ERROR`, this session's ops are then sent, and the unread rows stay stored for the next
  start; one that has not answered after 30 s is one `ERROR` per engine and nothing else, and its
  late answer is loaded and sent as usual. A failed open counts as a read that failed; the one `ERROR`
  is then the open's own (a `WARN` where there is no IndexedDB). *Order and size:* two ops conflict
  when they are LWW ops of one map and key, or OR ops of one map, key and tag. An op that is in no
  frame waits while an op it conflicts with is in one, named by a sent-batch record or on the wire,
  and has no answer, a frame of the same flush included; an answer is an acknowledgement, a permanent
  refusal, or the op's leaving the op log, while a refusal for the moment and an `ERROR` are none.
  Conflicting ops may share a frame, in op-log order. An op waits for its own slot only: those behind
  it are sent. The ops in no frame go in one frame when they fit it, at most 500 ops and 128 KiB
  encoded, one larger op alone; otherwise they are cut in op-log order, and a cut frame goes only
  while fewer than two frames are open, a frame being open while it has an op without an answer that
  was first handed over less than 30 s ago, over all connections. A frame sent again keeps its ops
  (clause (c)); those left when its last op has its answer go again together and never with an op that
  was in no frame. An answer starts a flush in the same step if the last one left an op unsent. What a
  provider with several nodes does not take of a frame stays behind with the later ops of its slots,
  and the others go on; it is tried again with the next flush, and after a second failure when the
  resend timer fires or a connection is admitted. An op whose frame alone is above 2 MiB − 64 KiB is not sent: the client refuses it itself, with the
  effects of a permanent refusal of code 413 (clauses (d) and (e) hold for it), once the frames of the
  flush are sent. `ORMAP_PUSH_DIFF` goes in parts of at most 128 KiB without the records above that
  size and those whose op the client would refuse, and no message above 2 MiB is handed to a
  connection. Over HTTP a 413 is a verdict on an op only when it was the whole request: with floors or
  queries beside it, it is sent once more without them. `IDBAdapter` for itself answers a
  read made before `initialize()` once the database is open, and rejects it when
  the open failed or the adapter was closed; it never says "nothing" for a database it did not ask. *Store:* within one client, writes reach the storage in
  the order they were made. `IDBAdapter` issues the writes queued while the database opened, in
  order, in the synchronous step that makes it ready; `EncryptedStorageAdapter` hands `put`,
  `remove`, `setMeta`, `batchPut`, `appendOpLog` and `commitWrite` to the wrapped adapter in call
  order, each waiting for the encryption of the calls before it and never for their storage, and closes that
  adapter in the same line, so the writes made before `close()` are stored; a `commitWrite`, `batchPut`
  or `deleteOps` of `IDBAdapter` that fails changes nothing; writes to
  a storage that did not open reject, are in no op log and are not sent; and writes paused by back-pressure form one line, in which the next may go only once the one before
  has issued its commit or ended without one, and which a new write joins while anyone is in it. The
  line keeps the order, not the bound: a write leaves it when its commit is issued and counts as
  pending when the commit returns, so one low mark can let the whole line go and the count exceed
  `maxPendingOps`.
  Whatever takes an op out of the op log checks the low mark, so a paused write goes on once room is
  made, whatever made it. **Not claimed:** the order after an op log that could not be read: an
  older stored write is sent in a later session, after a newer one of its key, and wins (TODO-1159);
  that a read that never answers lets anything be sent before a next start; the order of two writes
  of one key where the first was sent twice, its first copy is answered, and the server applies the
  second copy after the later write because it does not recognise it: `TOPGUN_NO_AUTH`, anonymous
  HTTP, an op without an origin, evicted evidence, a server without `TG-SYNC-005`, another node of a
  cluster; where both share a frame and the first alone is refused for the moment; and under
  `drop-oldest`, which takes the first out of the op log while its frame may be under way. A raw
  client, or one of an earlier version, that sends them in separate frames has no order: the server
  works on the frames of one connection at once (TODO-478). An op the server answers with `ERROR` for
  ever holds later writes of its key, and of the keys in its frame, for as long (TODO-1168). An op
  changed in place after it was sent, whose frame has grown above 2 MiB, is tried again for ever and
  holds its key; two tabs
  that both load a row (TODO-1096); that a connected client shows everything the server sends while
  the open runs: an LWW record is stored before the next one of its leaf or batch is applied, so of
  each only the first shows until the open has ended; under `drop-oldest`, a write made synchronously by an `operation:dropped` listener,
  which can reach the storage before the write that caused the drop; a row without an origin (no
  `crypto.getRandomValues`, or an adapter that drops the field), which only its id tells apart: one
  whose commit is still running when the read answers can be in the op log twice, and one dropped
  during the read whose delete has already finished comes back with it.
  (g) *Client.* The op row is the durable form of an OR write until the entries derived from its map
  are stored: the key's list of records, the map-wide tombstone set and the key's attribution
  bucket. *Apply:* a pending OR op is in memory from the step in which it enters the op log. The
  loaded ops are applied in the step in which the read of the stored ops settles, before any op can
  be sent and without waiting for a map's load; the maps they name are opened for it, except a name
  that is in use for an LWW map. A remove tombstones its tag and attributes it to its key, an add
  puts its record unless the tag is tombstoned; after a write's commit returned, what a response or
  a reset took back meanwhile is put back. *Store:* an entry is written only from a memory that holds
  what the entry stored: not while the map loads or is being reset, and never in a session in which
  its read failed, until a full resync can read it. A write commits its row at once in any case and
  carries the entries that may be written; every other change of an entry is owed and paid by one
  function, one run per map: the existence marker, then the tombstone set, the buckets, the lists. A
  loaded op owes only what the stored entries lack. **Not claimed:** a crash after an op was
  acknowledged and before its entries were paid, and the acknowledged writes to an entry that could
  not be read: this device lacks them until its next walk; the same for a crash inside a full resync,
  whose noted changes are either pending, and keep their rows, or known to the server; a commit that
  fails, whose change stays in memory, is owed like any other and is stored with the next change of
  the map, without an op; two tabs, each of which writes a list from its own memory (TODO-1096); a removed value that shows until the op log is read,
  when only its row knows of the remove and the map's load ends first, and a pending add that shows
  until the stored tombstones are read, when the removal reached this device before its ack; a
  removed record left in its stored list by a crash between the write of the tombstone set and that
  of the list: it is suppressed, and goes with the next change of the key or a full resync.
- **Stated residue — the id-less `"unknown"`.** When the answered message offers no op id to name,
  the ack still goes out, with the literal `"unknown"` in `lastId`: a client that sends id-less
  ops has no other acknowledgement to wait for, and the string names no operation. The SDK always
  assigns ids, so it never sends such a message, and under clause (b) it never applies that frame.
- **Stated residue — a provider that declares no transport.** It gets the match alone, so over a
  WebSocket to an already-released server that still sends the stray frame, a frame counter that
  happens to equal the last id of a batch in flight is applied. Every built-in provider that
  reaches a server declares its transport; only a third-party provider can be in this position.
- **Maintaining code:** the response-to-frame mapping, which builds no acknowledgement of its own,
  and the batch fold, which builds one from the ids of the batch it answers and sends no frame for
  an empty batch (`network/handlers/websocket.rs`); the `Ack` response variant, compiled out of
  every non-test build so that no handler can return one (`service/operation.rs`); the operation
  handlers, the only domain code that answers with an `OP_ACK` message, and only for a message
  that carried ops (`service/domain/crdt.rs`); the sent-batch registry — recorded when a batch is
  handed to the transport, or reported per frame by a provider that splits a flush across nodes —
  together with the ack handler's decision and the registry's prune, and the load of the op log; the op
  log itself with the hold and the pace, which are kept and not derived
  (`packages/client/src/sync/OutgoingOps.ts`, whose comment states what holds between two calls), the
  gate in `sendReady` and `syncPendingOperations`, and the bounds
  (`packages/client/src/sync/opFrames.ts`); the OR entries (`applyLoadedOrOps` there and
  `packages/client/src/utils/orMapStorage.ts`), and the retirement queue
  (`retireRows` and its drain; `packages/client/src/SyncEngine.ts`) with the calls it makes
  (`packages/client/src/utils/deleteOpRows.ts`, and `deleteOps` of
  `packages/adapters/src/IDBAdapter.ts`); the order of the writes (`queueOrExecute` and
  `open` there, `inTurn` of `packages/client/src/adapters/EncryptedStorageAdapter.ts`,
  and the line of `packages/client/src/sync/BackpressureController.ts`); the open of the storage and
  what the engine sees of it (`packages/client/src/utils/engineStorage.ts`, and `initialize`, `open`
  and `close` of `packages/adapters/src/IDBAdapter.ts`); and the pool's rule that only a node's current socket
  speaks for it, so a dropped socket cannot deliver a frame under the node's new connection
  (`packages/client/src/cluster/ConnectionPool.ts`). Citations are kept line-number-free on
  purpose, per `TG-OR-004`.
- **Clauses (b) to (g) are enforced client-side, not by the Rust fns cited below,** and the gate
  does not check them. Clause (b) is covered by four `packages/client` unit tests
  (`packages/client/src/__tests__/SyncEngine.test.ts`), each of which injects, byte for byte, a
  frame an already-released server really sends:
  `old-server frame: a results-less OP_ACK whose lastId answers no sent batch is not a verdict`,
  `old-server frame: a non-numeric lastId with no acceptance set is not a verdict`,
  `old-server frame: on HTTP, an ack without achievedLevel retires the answered batch` and
  `old-server frame: on WebSocket, a results-less OP_ACK without achievedLevel is not a verdict even when its lastId is the last id of a sent batch`.
  They are permanent: once the current server stops producing these frames, nothing else in the
  repository exercises them. Clause (c) is covered, in the same file, by
  `a refused op that is still in the op log keeps its sent-batch entry, so a late ack cannot retire an op its batch never carried`
  and
  `an ack that matches a refused op's entry does not free the key while the op can still be sent`,
  and in `packages/client/src/__tests__/SyncEngine.inflight.test.ts` by
  `case 7: 300 unanswered writes are all retired by their acks, in send order and in reverse`,
  `case 8: an op whose ack is ignored is re-sent alone at 10 s under its own key and retired`,
  `case 9: overlapping entries keep the registry within 2P entries and 4P ids` and
  `case 22: a sendable key held as a member of a newer entry keeps its key, and is retired`;
  clause (d) by `packages/adapters/src/__tests__/twoEngines.test.ts`:
  `an ack in one tab leaves the rows of another tab's unsent writes`,
  `acks in two tabs, interleaved, leave no row and lose none`,
  `an op both tabs loaded is sent by both and its row goes with the first ack`,
  `a tab that closes before its ack leaves its rows to the next one` and
  `rows acked out of order are not sent again after a restart`, and by
  `packages/client/src/__tests__/opRetirement.test.ts`:
  `nothing is sent during a slow op-log load, and an ack after it deletes only its rows`,
  `an ack does not reach a row whose commit has not returned`,
  `a rejected delete is retried without another ack, and then done`,
  `an ack that follows a failed delete does not lose the failed ids`,
  `an id stays in the retiring set until its delete resolved` and
  `close() makes one last attempt for what waits`;
  and the pool rule by
  `a frame from a socket the pool has dropped is not delivered under the node's new connection`
  (`packages/client/src/__tests__/ConnectionPool.test.ts`); clause (e) by
  `packages/client/src/sync/__tests__/OpOrigins.test.ts` and
  `packages/client/src/__tests__/opOriginEngine.test.ts`, among them
  `the floor passes an id only after its ack and its delete`,
  `a refused id pins its origin floor`,
  `the floor is bounded while a commit of that origin is unreturned`,
  `a rejected commit freezes its origin floor for good and rotates it (commitWrite)`,
  `an ack for an id before it is issued settles nothing`,
  `origins of loaded rows are never reported`,
  `a refusal of a current-origin op mints a new current origin; the old floor stays at the refused id`,
  `a floors frame follows the first non-refresh handleAuthAck of every socket (WebSocket)` and
  `a floors frame follows the first handleAuthAck after resetConnection()`, by
  `two tabs: each tab's ops carry its own origin, a row of the other tab is sent with the other tab's origin, and each tab reports only its own origins`
  (`packages/adapters/src/__tests__/twoEngines.test.ts`), and end to end by
  `tests/integration-rust/op-origin.test.ts`; clause (f) by
  `packages/client/src/__tests__/opLogLoad.test.ts` (the load, the gate, the failing and the silent
  read, the paused writes; shown red with loaded rows all first (M1), with the gate on the write
  path only (M2), with rows told apart by id alone (M3a) or by the tracked origins (M3b), with the
  gate waiting for the last sync time (M4a), with the 30 s timer opening it (M4b), and with a paused
  write leaving the line when it is released (M9a)), by `packages/adapters/src/__tests__/commitOrder.test.ts` over the real `IDBAdapter`
  (a write in every step from the open on, and the encrypting adapter; shown red with the replay
  that awaited each write, with a `remove` that takes no turn (M8a) and with a turn that waits for
  the storage (M8b); a read of the stored ops up to a macrotask before the adapter is opened, shown
  red with a read that does not wait for `initialize()` (M10); an op entry changed after the call, shown red
  with its plain fields read after the encryption (M11)), by
  `packages/client/src/__tests__/storageOpen.test.ts` over a storage whose open a test holds, ends or
  fails (shown red with engine reads that do not wait for the open (M2) and with background writes
  that reject after a failed one (M3b)) and `packages/adapters/src/__tests__/clientOpen.test.ts` over
  the real `IDBAdapter` (shown red with queued writes that stay pending after a failed open (M3c), and
  with an error of a missing IndexedDB that has no name (M4)), by
  `packages/adapters/src/__tests__/adapterAlone.test.ts` over the adapters without a client (shown red
  with a failed write that is not aborted, with a `getMeta` that does not wait for the open and with a
  salt stored by `setMeta`), and end to end by
  `tests/integration-rust/stored-writes.test.ts`, which without
  the clause ends on the older value on the server; its order and size by
  `packages/client/src/__tests__/backlog.test.ts` over a server that ends a connection on a message
  above 2 MiB and applies frames in the reverse of their arrival (shown red on the client before the
  rule, with a cut by count alone (M1), with no hold inside one flush (M2a), with cut frames alone
  holding (M2b), with only an op on the wire holding (M2c), with the key as the unit of OR ops (M2d),
  with a place that is never freed (M3a), a first hand-over time that starts anew on each connection
  (M3b), a refusal for the moment that frees the key (M3c), no limit of open frames (M3d) and an
  answer that starts no flush (M3e), with a refusal told at every flush (M4a) or before the frames go
  (M4b), and with every op measured (M5)), by `packages/client/src/__tests__/backlog.random.test.ts`,
  which after every step of random schedules over a WebSocket, two nodes and HTTP compares what
  `OutgoingOps` keeps with what the op log and the sent frames say (shown red with a released slot
  whose waiters are forgotten, and with a frame that keeps its place), by "no message of a push is above the bound of a frame" in
  `packages/client/src/sync/__tests__/ORMapKeyTombstones.test.ts` (shown red with a push cut between
  keys only (M6)), by "what goes into one request" in
  `packages/client/src/__tests__/HttpSyncRecovery.test.ts`, and end to end by
  `tests/integration-rust/backlog.test.ts`; clause (g) by
  `packages/client/src/__tests__/orMapStoredState.test.ts` over a storage whose calls a test holds,
  fails or cuts (shown red on the client before the clause, and with owed entries paid while the map
  loads (M1a), with the marker written last (M1c), with the loaded ops applied when the map's load
  ends (M2a) or to registered maps only (M2b), with a remove looked for by its tombstone alone (M2c),
  with an unreadable entry written by a later commit (M3), with an LWW map replaced by the loaded ops
  (M8), with an entry owed although its commit carried it (M9a) and with loaded ops that owe without
  a look at storage (M9b)), by `packages/client/src/__tests__/orMapStoredState.model.test.ts`, seeded
  schedules against a model of the server, by `packages/adapters/src/__tests__/loadWindow.test.ts`
  over the real `IDBAdapter`, plain and encrypting, and end to end by
  `tests/integration-rust/stored-writes.test.ts`. `check-invariants.sh` greps only
  `packages/server-rust/src` and `packages/server-rust/benches`, so a client citation cannot live
  in the field below.
- **Enforcing test:** clause (a) — `empty_op_batch_emits_no_frame`,
  `nested_empty_op_batch_emits_no_frame` and `ack_response_variant_emits_no_frame` in
  `websocket.rs`'s test module; `op_batch_empty_answers_with_no_frame` in `crdt.rs`;
  `refused_push_diff_answers_with_no_frame` and
  `ormap_push_diff_answers_with_no_frame_and_stores_data` in `sync.rs`.
- **Violation consequence:** permanent client-side acked-loss. A client that applies an
  acknowledgement no batch of its own earned marks pending writes synced and deletes their durable
  op-log rows; the server never received them, nothing re-sends them, and they are missing after
  the next reload — with no error on either side.
- **Discovered by:** TODO-738 (a search unsubscribe or an OR-Map push diff, answered with an
  `OP_ACK` carrying a dispatcher counter, retired writes made offline); closed by SPEC-380;
  witnessed end-to-end by `tests/integration-rust/stray-op-ack.test.ts`.
- **Status:** decided, **enforced** (clauses (b) to (g) client-side, as stated above).

### TG-SYNC-005: A client op the server has already applied is acknowledged and not applied again while the server runs

- **Scope:** the replay check and mark of a client operation under its key's writer
  (`service/domain/crdt.rs`), the evidence they read and write (`service/domain/crdt/applied_ops.rs`),
  a replay's own-only lane entry (`service/domain/fanout_lane.rs`) and its delivery
  (`service/domain/query.rs`), and the floors operation both transports dispatch before a frame's or request's operations
  (`network/handlers/websocket.rs`, `network/handlers/http_sync.rs`). The fields it reads are the
  ones `TG-SYNC-004` (e) defines: `opOrigin` on an op and `opOriginFloors` on a floors frame or an
  HTTP request.
- **Statement:**
  (a) *Identity.* An op has an identity `(origin, id)` only when it carries `opOrigin` and its `id`
  is a decimal id: the text matches `0|[1-9][0-9]*` and its value is at most `2⁵³ − 1`. Any other id
  (`"01"`, `"+1"`, `"1.0"`, `""`, `9007199254740992`), and an op without `opOrigin`, has none, and
  such an op is applied exactly as before.
  (b) *Scope.* Evidence is kept and looked up under the scope `(tenant, principal id, kind)` of the
  op's authenticated principal together with the origin, never under the origin alone; roles are not
  part of the scope. Only a WebSocket op or an authenticated HTTP op that carries a principal has a
  scope. An op on a `TOPGUN_NO_AUTH` server, WebSocket or HTTP (an anonymous HTTP caller exists only
  without a secret, `TG-AUTH-003`), an op of a trusted
  origin (cluster forward, backup, WAN) and the expiry sweep have none: they are applied as before,
  and floors they carry are ignored.
  (c) *Evidence,* in memory only. A *floor* `F(s, o)` is the largest floor this node received for
  the scope and origin; it is node-wide. A *mark* is kept per partition — the partition of the op's
  key, never the partition its context names — and maps an applied op's id to a 64-bit fingerprint
  of its map name and key, keyed at process start. Nothing of it is written to the WAL or the store.
  (d) *Check.* Under the key's writer, after every admission step (middleware and in-service) and
  before the fan-out admission, the stamp and the apply, an op with an identity and a scope is a
  replay iff `id < F(s, o)` or its partition holds a mark for that id with the op's fingerprint. A
  mark with another fingerprint is not a replay. A replay changes no record: no store or WAL write,
  no `SERVER_EVENT` but the one of `TG-OR-009` (e), which names to the sender of a skipped OR add that
  its tag is removed, no journal entry, no TTL re-anchor, no `stamps` entry. A replay that came over
  a WebSocket connection, has an id and is an LWW PUT with a record or a REMOVE is then given a
  cover stamp under the same writer (`TG-LIVE-008` (c)): the key's stored record is read, a lane
  ticket admitted, a stamp `r` minted and an own-only lane entry enqueued, and the op is answered
  as an accepted op (`TG-SYNC-001` (b)) with `r` in `replayStamps`; when the read fails (transient
  `Internal`) or the lane refuses (transient `Overloaded`) it is refused with that error, nothing is
  minted or enqueued, and the client resends it. A replayed OR add over a WebSocket connection whose
  slot cannot be read for `TG-OR-009` (e) is refused with the transient `Internal` in the same way.
  Every other replay is answered as an accepted op, with no stamp. Every copy that reaches the check counts once in
  `topgun_op_replay_skipped_total`, a refused one included (the check counts it before the
  refusal). An op that no longer passes admission is refused as any op, and the first
  application's effect stays.
  (e) *Mark.* An op whose apply returned `Ok` — also one that changed no entry — is marked after its
  fan-out enqueue and journal record and before its writer is dropped, with no `.await` in production
  code between the apply's return and the mark. Not marked: an apply that returned an error, an op
  refused at admission, a replay, an op whose id is below its floor at mark time. One op has one key,
  so every copy of it takes the same writer and the same mark partition, and check-and-mark is atomic
  across copies.
  (f) *Floors.* A floors frame or an HTTP request with a non-empty `opOriginFloors` from a caller
  with a scope is dispatched as one op-less operation, awaited to its outcome before the frame's or
  request's ops are dispatched, so on one frame or one request the ops see the floors it installed.
  The service sets `F(s, o) = max(F(s, o), v)` per entry and answers with nothing; a lower value is
  ignored. A floors operation that fails records nothing and is not retried by the server. A floor
  means what `TG-SYNC-004` (e) defines: every op of that origin whose id is a decimal id below it was
  accepted on an ack the reporting engine received; the batch-match ack is such an ack.
  (g) *Bounds.* Marks are at most `2²⁰` on the node: every partition keeps up to 2048 (its reserve),
  and above that takes from a shared pool of `2²⁰ − 271 · 2048 = 493 568`; floors are at most `2¹⁷`,
  64 stripes of 2048. A bound never refuses, delays or fails a write: the least recently touched
  evidence of the partition (marks, lowest ids first) or of the stripe (floors) is evicted, the mark
  being inserted is never evicted, and a partition below its reserve always keeps a new mark.
  (h) *Loss.* Evidence is lost at a process exit and on eviction, and lost evidence makes a later
  replay apply — never a refusal and never a skip of an op that was not applied. After a restart the
  clients re-report their floors on their new sockets, so replays below a floor are skipped again;
  the marks of ops whose WAL frames were above their partition's applied watermark at the restart
  are rebuilt from those frames (`TG-WAL-016`), and no other mark is.
  (i) *Displacement.* What one subject (`TG-RATE-002` (a)) displaces of other scopes' evidence on a
  node is bounded by its op budget: *evidence entries it displaces in time t ≤ the tokens it is
  charged in t ≤ burst + rate · t*. Every eviction of another scope's evidence is caused by exactly
  one insert in the evicting partition (a mark) or stripe (a floor) — a check, a replay, an id
  reused on another key, a floor raise and `touch_marks` insert nothing and evict nothing of
  another scope — and every insert takes one charged unit: a mark one applied client op, a floor
  one decoded `opOriginFloors` entry, each charged one token (`TG-RATE-001` (a), `TG-RATE-002`
  (f)). At the defaults (2·10⁴ tokens/s, burst 4·10⁴) one subject needs about 50 s to fill the
  2²⁰ marks and about 4.6 s to fill the 2¹⁷ floors, and displaces at most 2·10⁴ entries a second
  after that. The bound is on evidence **entries**, not on ops made at-least-once: one displaced
  floor uncovers every op of the victim's origin below it whose mark `touch_marks` already dropped,
  in practice the victim's in-flight resend window. No per-principal or per-tenant share of the
  evidence is kept: a per-principal quota is circumvented by minting principals and would cap a
  shared principal's (a service account's, the MCP server's, guests sharing one `sub`) own
  evidence below its write share; a tenant's share is the tenant op ceiling `TG-RATE-002` leaves
  open (TODO-1042), which this same charge would bound; and once evidence is durable (TODO-1069)
  an in-memory eviction is a cache miss, so a quota in the index would protect nothing.
- **Visible to an operator:** `topgun_op_replay_skipped_total{evidence="floor"|"mark"}`,
  `topgun_op_replay_evictions_total{evidence="mark"|"mark_superseded"|"floor"}` and the gauges
  `topgun_op_replay_marks` and `topgun_op_replay_floors`, all registered at zero before the first
  scrape. An evicted mark counts `mark` when its id was at or above its floor (a later replay of that
  op is applied) and `mark_superseded` when it was below (the floor still covers it). No log line,
  metric label or frame to another client carries an origin.
- **Not claimed:**
  - Applied once across a restart, except below a re-reported floor or for an op whose frame was
    above its partition's applied watermark at the restart (`TG-WAL-016`): an op applied before a
    restart, never acknowledged and already stored is applied again when it is re-sent (tracker
    TODO-1069, durable evidence).
  - A cluster: evidence is node-local, a re-send that reaches another node is applied there, and a
    floors frame reaches one node.
  - Unauthenticated callers (a `TOPGUN_NO_AUTH` server, WebSocket or HTTP): no de-duplication.
  - An acknowledged write that a backup restore, an engine or data-directory rollback or a wiped
    data directory removed, or that was lost in the `batched` fsync window (`TG-WAL-002`): it stays
    absent even when a stale copy arrives below a re-reported floor, because a floor proves the op
    was accepted, not that the store still holds it (TODO-653).
  - An adapter that breaks the op-row contract by reissuing an id under a live origin for the same
    key: the new op is taken for the applied one and skipped, a lost write the fingerprint cannot
    catch.
  - An op whose apply was cut after it changed something (an operation timeout inside the apply, a
    refused write-through, a panic): it is not marked and is applied again, as before (TODO-992,
    TODO-1090).
  - Isolation of evidence between subjects: any subject can make others' replays at-least-once by
    displacing their evidence (never a lost write, (h)), at no more than its op-budget rate (i).
    The bound does not cover: a frame or request whose cost exceeds the burst, which is charged the
    burst (`TG-RATE-001`, TODO-797); more than one node, since budgets are per node;
    `TOPGUN_OP_RATE_PER_SEC=0`, which turns the budgets off; many subjects, which displace in
    proportion to their number, unbounded for guests per tenant (TODO-1042); pool slots, which stay
    with the partition that took them, from any subject's writes, while every other partition keeps
    its 2048-mark reserve.
  - A cheap floors frame for a client with many origins: a client that holds n ≤ 64 floors pays n
    tokens per floors frame (at most one a second while a floor rises, plus one per admission),
    because it re-sends every floor it holds — at most 0.32 % of the default rate, significant only
    under budgets below about 64/s or bursts below 64. Sending only the floors that rose is
    TODO-1109.
  - Attribution: no metric says which subject displaced evidence; a principal label would carry
    what no label may carry here.
  - Floor entries the decoder drops (more than 64 origins, a value above `2⁵³ − 1`): dropped silently
    and counted nowhere — the safe direction.
- **Maintaining code:** the identity, scope, check, mark, floor raise, eviction and series of
  `AppliedOps` (`service/domain/crdt/applied_ops.rs`); the check and mark around the apply in
  `apply_op_under_writer`, the cover stamp of `cover_replay` and the floors arm of the batch handler
  (`service/domain/crdt.rs`); `LaneEntry`'s own-only flag and `deliver`
  (`service/domain/fanout_lane.rs`); `enqueue_own_confirm` and `deliver_own_confirm`
  (`service/domain/query.rs`); the
  shared helper that builds the floors operation from the original frame and routes it by its first
  origin, and its awaited dispatch before the ops (`network/handlers/websocket.rs`,
  `network/handlers/http_sync.rs`). Citations are kept line-number-free on purpose, per `TG-OR-004`.
- **Enforcing test:** in `crdt.rs`'s `tests::op_replay`: `a_replayed_lww_put_does_not_undo_a_newer_write_of_another_principal`,
  `a_replayed_remove_does_not_delete_a_newer_value`,
  `a_replayed_or_add_after_its_or_remove_and_the_tombstones_prune_adds_no_entry`,
  `two_copies_of_one_op_parked_before_the_writer_apply_once`,
  `a_batch_that_failed_at_op_n_after_applying_the_ops_before_it_applies_only_op_n_when_re_sent`,
  `an_op_sent_as_client_op_with_no_partition_in_its_context_and_then_in_an_op_batch_is_applied_once`,
  `an_apply_that_returns_an_error_leaves_no_mark_so_the_re_send_applies`,
  `a_future_dropped_at_after_apply_park_leaves_no_mark_so_the_re_send_applies`,
  `a_replay_is_acknowledged_as_accepted`, `an_anonymous_http_op_is_applied_twice`,
  `a_trusted_origin_op_is_applied_twice`,
  `evidence_of_one_scope_is_not_consulted_for_another_tenant_id_or_kind`,
  `a_batch_carrying_floors_and_ops_raises_the_floors_before_its_ops`,
  `no_log_of_the_floors_and_replay_scenarios_names_the_origin` and
  `a_replay_the_maps_schema_now_refuses_is_rejected_and_the_first_value_kept` (clauses a, b, d, e, f);
  in `crdt.rs`'s `tests::op_replay::replay_cover`, clause (d)'s cover stamp:
  `tg_sync_005_a_replay_refused_at_the_lane_is_resent_and_counted_again` (red on the tree that
  acknowledges a replay the lane refused),
  `tg_sync_005_a_replay_whose_read_fails_holds_no_ticket` (red on the tree that takes a failed read
  for an absent record) and
  `tg_sync_005_http_and_or_replays_get_no_cover_stamp` (red on the tree that covers every replay
  that came over a connection);
  in `applied_ops.rs`: `decimal_ids_have_identity_and_other_texts_do_not`,
  `marks_are_not_consulted_across_scopes`, `principals_differing_only_in_roles_share_one_scope`,
  `a_mark_with_another_fingerprint_is_not_a_replay`, `an_id_below_a_raised_floor_is_a_replay_by_floor`,
  `a_lower_floor_is_ignored_and_a_higher_one_is_taken`, `no_false_skip_over_random_sequences`
  (clauses a–d, f, h), `marks_never_exceed_reserve_plus_pool`, `the_inserting_mark_is_never_evicted`,
  `a_partition_below_its_reserve_keeps_a_mark_while_the_pool_is_exhausted`,
  `eviction_counts_mark_superseded_and_floor_separately`, `the_check_frees_a_node_emptied_by_its_floor`,
  `concurrent_partitions_never_exceed_the_mark_cap_and_balance_the_pool` (clause g),
  `replay_series_render_at_zero_on_a_fresh_recorder` and
  `replay_series_move_on_replay_eviction_mark_and_floor` (the series); in `websocket.rs`:
  `a_websocket_frame_carrying_floors_and_ops_raises_the_floors`,
  `a_floors_frame_inside_a_batch_envelope_raises_the_floors`,
  `floors_frames_are_routed_by_their_first_origin` and
  `a_replay_of_an_op_a_policy_now_denies_is_refused_and_keeps_the_first_value`; in `http_sync.rs`:
  `an_http_request_carrying_floors_and_ops_raises_the_floors`. Clause (i), the charge of a floors
  entry: `a_floors_entry_costs_one_token_like_an_operation` (`websocket.rs`),
  `a_sync_requests_floors_entries_are_charged` and `a_sync_requests_floors_entries_drain_the_budget`
  (`http_sync.rs`), and `tests/rate_limit_envelope_integration.rs` ::
  `a_floors_frame_drains_the_bucket_by_its_entry_count`. End to end, against the real server
  and the TypeScript client: `tests/integration-rust/op-replay.test.ts`.
- **Violation consequence:** in one direction a lost write: an op skipped as a replay that was never
  applied is acknowledged, retired on the client and missing on the server, with no error on either
  side. In the other a duplicate: an applied op that is not skipped is applied again under a fresh
  server stamp, so an LWW write or a REMOVE can undo a newer write another device made meanwhile —
  the double-apply `TG-SYNC-001` (c) and `TG-SYNC-003` describe.
- **Discovered by:** TODO-1069 (a client op re-sent after a lost acknowledgement, a timeout or a
  reload was applied again and could undo a newer write); the server side of the op origin that
  `TG-SYNC-004` (e) gave every op row.
- **Status:** decided, **enforced** while the server runs; across a restart only below a re-reported
  floor (Not claimed above).

### TG-NAME-001: Map names are stored as their bytes in the map registry; the table-per-map names exist only in a legacy file, which the one-time migration decodes totally and injectively and copies without renaming

- **Scope:** `RedbDataStore` (`EngineMapDataStore` over `RedbKvEngine`) for every name the store
  accepts; the legacy table-name mapping `table_name_for` and its inverse `decode_table_name`,
  used only by the one-time migration of a table-per-map store file (`TG-ENG-007`).
- **Definitions:** `S` (storable) = names that are non-empty, do not end in `__backup` and contain
  no U+0000. `V` (identifier class) = members of `S` matching `^[a-zA-Z_][a-zA-Z0-9_]*$` — exactly
  the set the store accepted before map names left the identifier class. `W` = `S \ V`.
  `table(n, backup)`, the legacy mapping: for `n ∈ V` → `"map__"+n` / `"map__"+n+"__backup"`; for
  `n ∈ W` → `"mapr__"+n` / `"maprb__"+n`.
- **Statement:**
  1. *New format.* A map name is stored as its UTF-8 bytes in the map registry of the data
     directory's store (`TG-ENG-005`); no redb table carries it. The store still refuses every name
     outside `S` (`check_map_name`, applied by `EngineMapDataStore` before anything touches the
     engine). The reason this set is kept in the new format is **compatibility of the
     input contract** (`TG-NAME-002`): every client and every older store refuse the same names, so a
     name one of them accepts is accepted by all. It is **not** a table-name collision, which the
     registry no longer has. The write-behind refuses the same names at its admission, for every
     origin, before the WAL append (`TG-WB-012`), so the store's check is the last line only for
     writes no admission checked: WAL recovery of a frame an older binary acknowledged, and direct
     inner-store writes.
  2. *Legacy decode.* A legacy table name decodes by exactly one of four rules: `mapr__X` →
     `(X, primary)`; `maprb__X` → `(X, backup)`; `map__X__backup` with `X ∈ V` → `(X, backup)`;
     `map__X` with `X ∈ V` not ending in `__backup` → `(X, primary)` — the four ranges
     `P_new = "mapr__"·W`, `B_new = "maprb__"·W`, `B_old = "map__"·V·"__backup"`,
     `P_old = "map__"·V` — and is accepted only if it round-trips: `table(X, backup) == name`. The
     ranges are pairwise disjoint (byte 3 is `_` in `P_old ∪ B_old` and `r` in `P_new ∪ B_new`;
     byte 4 separates `P_new` from `B_new`; `"map__"+a == "map__"+b+"__backup"` would need
     `a ∉ S`), so the decode is total on the image of `table` and injective. Any other table name,
     any multimap table and any table whose key/value types are not `&str`/`&[u8]` refuses the
     migration, and the legacy file is left as it was.
  3. *Nothing renamed.* After a migration `list_maps` equals the `list_maps` of the legacy file
     byte for byte, and every row's key and value bytes are preserved (values are copied verbatim,
     not decoded).
- **Maintaining code:** `packages/server-rust/src/storage/datastores/redb.rs` — the legacy
  decoder `decode_table_name`, `read_legacy_catalog`, `table_name_for` (refusal plus mapping in
  one call, so no legacy table name is obtainable for a name outside `S`) and the copy and
  verification of the migration; `engine_store.rs` — the map registry and `check_name`. Citations
  are kept line-number-free on purpose, per `TG-OR-004`.
- **Enforcing test:** `table_names_keep_the_old_class_and_prefix_the_new_class` (the four ranges,
  their disjointness and the sharp cases of the legacy mapping),
  `store_refused_names_reach_no_table_and_backups_stay_unlisted` — in `redb.rs`'s test module,
  which stays redb-only as the migration source and leaves with TODO-946;
  `s36_every_store_admitted_map_name_round_trips_through_the_registry_under_its_own_bytes` — in
  `engine_store_tests.rs`, on every engine;
  `m02_a_legacy_file_is_migrated_byte_for_byte_and_kept_under_the_pre_migration_name`,
  `m03_list_maps_after_a_migration_equals_the_legacy_list_maps` and
  `m07_a_legacy_table_that_is_not_a_store_table_refuses_the_migration` — in
  `redb_migration_tests.rs`. What an older binary does on a migrated store is stated by
  `TG-ENG-007` and proven by the two-binary run `tests/integration-rust/map-name-rollback.test.ts`
  (the rollback rule in `packages/server-rust/docs/ROLLBACK.md`); it needs the older binary, so CI excludes it and it is run
  locally.
- **Violation consequence:** two legacy tables would be copied into one map, or a primary read as
  a backup and dropped from `list_maps`, so the migrated store serves Merkle root 0 for durable
  data; or a map is renamed by the migration and its data is unreachable after the upgrade; or a
  name one client accepts is refused by another store.
- **Discovered by:** the map-name durability investigation of TODO-751 (acked writes to
  `user-profiles` / `users/profiles` gone after a restart on redb); SPEC-381a; rewritten for the
  data-directory store by SPEC-394d.
- **Status:** decided, **enforced**.

### TG-NAME-002: A name outside the admissible set is refused before the WAL append and before the ack

- **Scope:** the server binary's operation pipeline, which always installs the authorization
  layer (`bin/topgun_server.rs`: `build_operation_pipeline(router, &config,
  evaluator_for_factory.clone())`, the evaluator always passed as `Some`), for operations of
  origin `Client`, `HttpClient` or `Anonymous` in the enumerated families. **Excluded:** a pipeline
  built without the layer (the bench load harness and the test callers that pass `None`); trusted
  origins.
- **Definitions:** `S` as in TG-NAME-001. `N` (admissible at ingress) = members of `S` of at most
  512 bytes of UTF-8; `N ⊆ S`.
- **Statement:** for every operation of origin `CallerOrigin::Client | HttpClient | Anonymous`
  dispatched through that pipeline and belonging to one of the **enumerated families** — `ClientOp`
  (LWW `PUT`/`REMOVE`, OR `OR_ADD`/`OR_REMOVE`), `OpBatch` (every op), `EntryProcess`,
  `EntryProcessBatch`, `ORMapPushDiff`, `QuerySubscribe`, `Search`, `SearchSubscribe`,
  `HybridSearch`, `HybridSearchSubscribe`, `SyncInit`, `MerkleReqBucket`, `ORMapSyncInit`,
  `ORMapMerkleReqBucket`, `ORMapDiffRequest`, `VectorSearch` — if any carried map name `n ∉ N`, then: the operation
  returns `OperationError::InvalidMapName` (disposition `Permanent`), the inner service is never
  called, no WAL frame is appended and no `OP_ACK` is sent for the refused operation. For an
  `OpBatch` the unit is the **sub-batch** (the ops of the batch that share a partition), and the
  outcome depends on whether its ops carry ids (`ClientOp.id` is an `Option`):
  - *every op of the refused sub-batch carries an id* — the sub-batch is re-dispatched one op at a
    time; the refusal is attributed to the offending op(s), and each valid op of that sub-batch is
    applied exactly once (the first dispatch applied nothing — TG-SYNC-003);
  - *any op of the refused sub-batch has no id* — the sub-batch is NOT re-dispatched: it is refused
    whole, **none of its ops is applied**, valid ones included, and the batch is answered with one
    batch-level `ERROR` carrying code 400, which names no operation.

  Sub-batches of the same batch that hold no name outside `N` are dispatched as before.
- **Not covered, and why none is a durability hole:** two families carry a `map_name` field and
  are not checked — `RegisterResolver` and `JournalSubscribe` (an `Option`). Neither
  of them makes a durable store write under that name (registration / subscription paths),
  so a refused-shape name there cannot become an acked-then-lost write. Their siblings in the
  authorization bypass group (`JournalRead`, `UnregisterResolver`, `ListResolvers`) are in the
  same position. `TopicPublish` and `CounterSync` carry a topic / counter name, not a map name.
- **Stated boundaries:** (a) Trusted origins (`Forwarded`, `Backup`, `Wan`, `System`) early-return
  in `AuthorizationService::call`. Those that write through the write-behind are refused at its
  admission, before the WAL append and the ack (`TG-WB-012`). Backup-space writes go through
  `add_backup` / `remove_backup`, which are synchronous and checked by the inner store
  (`write_ops`, `check_map_name`) before anything is acknowledged, not through write-behind
  admission. The store's own check (TG-NAME-001) remains the last line for WAL recovery and
  direct inner-store writes. (b) HTTP `/sync` passes through the pipeline and is covered: its
  operations by the same per-op fold as an `OpBatch`, its queries as `QUERY_SUB`s. (c) The invariant states what the server
  does, not what the client is told: on the single-message WebSocket path a refusal produces no
  frame, except a refused `QUERY_SUB`, which is answered with one `QUERY_RESP` carrying its query
  id and `code: QUERY_FAILED` and naming no map (`TG-LIVE-006`), as a refused query over HTTP `/sync`
  is with its item, and except a refused request of a map's sync walk, which gets an `ERROR` that
  names it (`TG-SYNC-006`). (d) A pipeline built **without** the authorization layer is outside the invariant:
  `build_operation_pipeline` installs `AuthorizationLayer` only when it is given an evaluator. The
  callers that pass `None` are the bench load harness and tests; no shipped path builds such a
  pipeline.
- **Maintaining code:** `service/middleware/authorization.rs` ingress check;
  `network/handlers/websocket.rs` `is_redispatchable`; the layer is installed by
  `service/middleware/pipeline.rs` `build_operation_pipeline` when it is given an evaluator, which
  the server binary always does. Citations are kept line-number-free on purpose, per `TG-OR-004`.
- **Enforcing test:** `a_name_outside_the_admissible_set_never_reaches_the_inner_service` (every
  checked family × every refused name, under both policy-store states) and
  `a_refused_op_in_any_batch_position_refuses_the_whole_dispatch` (an offending op in a non-first
  position), both in `authorization.rs`'s test module. The two `OpBatch` outcomes (with ids / with
  an id-less op) and the per-path wire behaviour are proven at the wire by
  `tests/integration-rust/map-name-refusal.test.ts`, including the `QUERY_FAILED` answer to a
  refused `QUERY_SUB`.
- **Violation consequence:** a write the store cannot hold is acknowledged and then lost at flush
  — acked-then-not-durable — and its WAL frame fails replay on every boot and pins that
  partition's WAL GC.
- **Discovered by:** the same investigation as TG-NAME-001: nothing checked a map name before the
  ack; SPEC-381a.
- **Status:** decided, **enforced**. Stated limit, not a gap in the invariant: on the
  single-message paths the refusal sends no frame (tracker TODO-744), except a refused
  `QUERY_SUB`, answered `QUERY_FAILED` (`TG-LIVE-006`), a refused search, answered with an
  error (`TG-SRCH-001`), and a refused request of a map's sync walk, answered with an `ERROR` that
  names it (`TG-SYNC-006`).

### TG-SYNC-006: A map a client has open holds what the server has, and gets every change

- **Scope:** the TS client (`SyncEngine`) on a WebSocket connection to a single (non-cluster) server,
  for each map it has open, LWW or OR: one opened with `getMap` or `getORMap`, and every OR-Map the
  device has stored, which the client opens itself at each connection. The server's followers
  (`QueryRegistry::follow`) and its two sync init handlers.
- **Statement:**
  - (a) *One request.* The client sends one sync init for the map: at the admission of the connection,
    or in the step that opens the map if that is later. An OR init still waits for the held-map
    snapshot, the op log and the map's load (`TG-MRK-002`). An LWW init waits for nothing, so the
    client follows the map while it loads it; what waits for the load, for at most 5 s, is the comparison
    of the roots. An init the transport did not take is sent on the next connection. A sync request that failed is named to the client and sent
    again, unless the refusal cannot change: see *No request is lost* below.
  - (b) *Follow, then read.* The server makes the connection a follower of the map before it reads
    anything for the answer. A second init enters no second follower, an init without a connection and a
    refused one (`TG-AUTHZ-001`) none. A follower ends with its connection, at the latest when the last
    request in flight has ended (`TG-WS-005`).
  - (c) *Every change.* Every change of a value that is applied after that, a remove a device hands back
    with `ORMAP_PUSH_DIFF` included, is sent to the follower as a `SERVER_EVENT`, once however many queries of the map the connection has, or its connection ends
    (`TG-LIVE-003`, `TG-LIVE-004`); the writer's own change is covered by its acknowledgement.

  So once the walk has drained, the map holds the server's state. Why there is no gap: a write is
  applied, also in the write buffer the snapshot reads, before it asks for the map's receivers
  (`TG-FAN-001`). If it asks after the follower was entered, it is delivered. If it asks before, it was
  applied before that, and so before the snapshot. A change that comes both ways is harmless: LWW
  merges by stamp, OR by tag. An LWW REMOVE event has no stamp, so the client takes no key from a leaf
  that an event removed since the walk began; a later PUT event lifts that.

  *No request is lost.* `SYNC_INIT`, `ORMAP_SYNC_INIT`, the two bucket requests and `ORMAP_PUSH_DIFF`
  wait for one of 8 turns of the node, first come first served, instead of being refused by a full
  inbox. The turn is given back when the worker has answered, before the answer is sent; a wait for one
  ends with the connection, and a turn is a sign of life of its connection as a `PING` is. Each of the
  first four, sent as its own frame, has one end: its answer, an `ERROR` whose `details` name it
  (`type`, `mapName`, `path`), or the end of the connection. A record that cannot be read fails its
  leaf, and a path the map does not have gets a leaf without records. The client sends the named
  requests again together, after 1 s, 2 s and so on up to 30 s, each time a random half to the whole of
  that; an answered sync request makes the next delay 1 s again. 400, 403, 413, 422 and 501 cannot change:
  the client logs one line for the map and does not repeat the request.
- **Not claimed:**
  - An LWW key the device has stored that was removed while the client was not connected, or before (b)
    on this connection: it stays on the device (TODO-736; `TG-LWW-002`).
  - A REMOVE of another client delivered after the device's own newer PUT of the key was acknowledged:
    it takes the key off the device until the next connection (TODO-918; `TG-LWW-001`, Not claimed 5).
  - The time between the opening and the end of the first walk, and any sign for it. Turns go by
    request, so a new client waits behind up to 32 requests of each other connection, and a connection
    that gets no turn for the idle limit, with its `PING` unread, is still closed.
    While a client walks a very large map, its other requests, a query included, wait behind its own
    sync requests: the server reads the frames of a connection in order.
  - An answer while only pushes of the client are worked off: an `ORMAP_PUSH_DIFF` has none, and a
    `PING` behind them waits too. A client that hears nothing for 15 s reconnects (`TG-WS-003`). A 2.x
    client sends back every record it pulls into an OR-Map, so many that open a large one for the
    first time at once may each reconnect once.
  - A map whose sync the server refuses for good, or keeps failing: it stays as it is. An
    `ORMAP_PUSH_DIFF` that fails is not named; the next walk pushes again.
  - A 2.x server, which names no failed request; a 2.x client, which repeats none.
  - The deletion of a tenant (`TG-TEN-002`) and the write-back of an embedding, which send no event: a
    connected client keeps the deleted rows, and sees the written-back record at its next walk.
  - HTTP `/sync`, which drops both inits and brings no changes of maps (`TG-LWW-001`, Not claimed 8).
    A cluster: whether a change applied on another node reaches a follower.
  - A server without followers (2.x) with this client: a map opened late gets its content, and changes
    only while a live query is on it. A 2.x client with this server: a map opened before the connection
    is followed; one opened later is not asked for.
  - A policy that changes while a client follows a map (`TG-AUTHZ-001`, Stated limits), and a write
    that was refused after it had changed memory (TODO-992).
  - A way to close a map, or a limit on how many a connection follows.
- **Maintaining code:** `service/domain/sync.rs` — `follow`, `handle_sync_init`,
  `handle_ormap_sync_init`, `SyncSessionRegistry`; `service/domain/query.rs` — `QueryRegistry::follow`,
  `has_receiver`, `subscribers`, `remove_from`, `unregister_by_connection`; `query/sub_index.rs` —
  `MapIndex::follow`, `has_receiver`, `remove_connection`; `service/domain/crdt.rs` —
  `broadcast_server_event`; `service/dispatch.rs` — `sync_turn`; `network/handlers/websocket.rs` —
  `SyncRequest`, `dispatch_one_message`; `service/domain/sync.rs` — `lww_leaf`, `merge_pushed_entries`;
  `packages/client/src/SyncEngine.ts` — `registerMap`, `startMerkleSync`,
  `syncLwwMap`, `syncOrMap`, `askedMaps`, `syncRequestFailed`, `lwwRestored`,
  `handleConnectionLost`; `packages/client/src/sync/MerkleSyncHandler.ts` — the count of open requests.
- **Enforcing test:** `a_write_around_a_sync_init_is_in_its_snapshot_or_delivered`,
  `a_second_or_sync_init_is_answered_from_a_fresh_snapshot`,
  `a_connection_that_sent_a_sync_init_receives_the_maps_events_once`,
  `a_refused_sync_init_follows_nothing`, `a_disconnect_touches_no_other_connections_sessions`
  (`service/domain/sync.rs`); `a_maps_receivers_are_its_queries_owners_and_its_followers`,
  `a_map_with_followers_only_fans_out_writes_and_no_replay`,
  `the_removals_visit_no_map_of_other_connections`,
  `a_follower_entered_during_a_removal_is_not_lost` (`service/domain/query.rs`);
  `a_remove_handed_back_reaches_the_followers`,
  `a_push_cut_after_it_changed_memory_is_in_the_root_once_it_is_repeated`,
  `an_lww_path_the_map_does_not_have_is_answered_with_an_empty_leaf`,
  `an_or_path_the_map_does_not_have_is_answered_with_an_empty_leaf`,
  `an_lww_leaf_request_fails_when_a_record_cannot_be_read` (`service/domain/sync.rs`);
  `a_sync_init_in_flight_when_its_connection_ends_leaves_no_follower`,
  `every_failed_sync_request_is_named`, `a_sync_request_over_the_op_budget_is_named`,
  `a_named_refusal_waits_for_a_place_in_a_full_queue`,
  `a_named_refusal_that_finds_no_place_ends_with_the_connection`,
  `a_storm_of_sync_requests_refuses_nobody`, `a_wait_for_a_turn_ends_with_the_connection`,
  `a_turn_counts_as_a_sign_of_life`, `a_client_that_does_not_read_holds_no_turn`
  (`network/handlers/websocket.rs`); the simulation test
  `a_map_opened_under_writes_and_faults_ends_as_stored` (`tests/simulation/open_map.rs`); on the client
  `packages/client/src/__tests__/openMapSync.test.ts` and `packages/react/src/__tests__/openMaps.test.tsx`;
  over a real server `tests/integration-rust/open-map.test.ts`. The table below names the mutants
  each was shown red on.
- **Violation consequence:** a map stands still or stays empty while the client reports `CONNECTED`; an
  app that writes back what it read there overwrites newer values.
- **Discovered by:** TODO-1272 (a map opened on an open connection was never asked for, and a map
  without a live query got no changes); SPEC-485.
- **Status:** decided, **enforced** within the gaps above.

| Enforcer | What it covers | Where it runs |
|----------|----------------|---------------|
| `a_write_around_a_sync_init_is_in_its_snapshot_or_delivered` (`sync.rs`) | (b), (c), order forced with a hook on either side of the snapshot's build, LWW and OR: a write before the init, before the snapshot, before the answer and after it is in the snapshot or delivered. Shown red on the tree without followers and on the one that follows after the snapshot is built | CI (`cargo test`) |
| `a_second_or_sync_init_is_answered_from_a_fresh_snapshot` (`sync.rs`) | (b): a second OR init at an unchanged epoch shows an add made since the first. Shown red on the tree that rebuilds a session only when the epoch moved | CI (`cargo test`) |
| `a_connection_that_sent_a_sync_init_receives_the_maps_events_once` (`sync.rs`) | (c): the receivers of a write — a connection that only asked, once also after a second init and beside a query; not the writer; nobody for an init without a connection. Shown red on the trees where only the LWW init follows, that send to the queries' owners and then to the followers, and that send to the writer | CI (`cargo test`) |
| `a_refused_sync_init_follows_nothing` (`sync.rs`) | (b): an init the policy refuses enters no follower. A guard: the check runs before the handler | CI (`cargo test`) |
| `a_maps_receivers_are_its_queries_owners_and_its_followers` (`query.rs`) | the receivers through every order of `follow`, `register`, unsubscribe and disconnect; a follower is no query; nothing is left at the end. Shown red on the trees without the clean-up, that drop the entry with the last query, that keep a map on its connection's list, and whose `follow` leaves the cached set | CI (`cargo test`) |
| `a_map_with_followers_only_fans_out_writes_and_no_replay` (`query.rs`) | the two enqueue decisions. Shown red on the tree whose write asks for a query and on the one whose replay asks for a receiver | CI (`cargo test`) |
| `the_removals_visit_no_map_of_other_connections` (`query.rs`) | an unsubscribe and a disconnect beside 10,000 maps others follow visit only their connection's own. Shown red on the tree whose removals walk every entry | CI (`cargo test`) |
| `a_follower_entered_during_a_removal_is_not_lost` (`query.rs`) | the race between `follow` and the removal of the emptied entry, 5,000 rounds. Shown red on the tree that enters the follower after it released the entry's guard | CI (`cargo test`) |
| `a_sync_init_in_flight_when_its_connection_ends_leaves_no_follower` (`websocket.rs`) | (b): over a real socket, an LWW and an OR init whose handlers run after their connection was released, closed by the client or cancelled, leave no follower. Shown red on the tree without the second release | CI (`cargo test`) |
| `a_disconnect_touches_no_other_connections_sessions` (`sync.rs`) | the end of a connection waits for no other connection's sessions. Shown red on the tree that walks all sessions | CI (`cargo test`) |
| `a_map_opened_under_writes_and_faults_ends_as_stored` (`tests/simulation/open_map.rs`) | (b), (c) on the in-memory trees: a map opened under a writer, with the other nodes partitioned, ends as stored; so does one on a node that was killed and started again. Its events are applied after the walk, so a remove that overtakes a leaf is not covered. Shown red on the tree without an OR follower | CI (`cargo test --test simulation`) |
| `openMapSync.test.ts` (`packages/client/src/__tests__`) | (a): one init per map and connection, opened before, in the listeners of, during and after the admission, and again after a reconnect; an init not taken goes on the next connection; the epochs of `TG-MRK-002`. Shown red on the trees whose `registerMap` does not ask, without the mark, that clear the mark at the sync start, that keep the marks or the held maps over the loss | CI (`pnpm test`) |
| `openMaps.test.tsx` (`packages/react/src/__tests__`) | a page mounted on an open connection, left and entered again. Shown red on the tree whose `registerMap` does not ask | CI (`pnpm test`) |
| `syncRetry.test.ts` (`packages/client/src/__tests__`) | the repeat of each kind of request and its delay, the codes that are not repeated, the end with the connection; a remove while a walk runs; an empty server root; a map opened late that is asked for at once and compared after its load, also one that fails or does not end. Each was shown red on a mutant | CI (`pnpm test`) |
| `sync-storm` (`tests/integration-rust`) | 40 clients open a map of 2,000 rows at once, LWW and OR: all hold it, and the server sends no `ERROR` | CI (`pnpm test:integration-rust`) |
| `open-map` (`tests/integration-rust`) | end to end, LWW and OR, over the in-memory store and RocksDB: no query, a late opening, a late query, a query closed and opened again, a writer that does not pause, a reconnect. Every case shown red on the build before followers | CI (`pnpm test:integration-rust`) |

### TG-AUTHZ-001: A client operation that names a map or a topic is authorized against it, and a journal event reaches a principal only for a map it may read

- **Scope:** the server binary's operation pipeline (which always installs the authorization layer,
  as in TG-NAME-002) and the event journal it wires the same `PolicyEvaluator` into, for operations
  of origin `Client`, `HttpClient` or `Anonymous`. **Excluded:** trusted origins (they early-return
  in `AuthorizationService::call`); a pipeline or journal built without an evaluator (bench and
  tests), where every non-reserved map is readable.
- **Statement:** (1) every client operation that carries a map name or a topic is checked by
  `classify_operation` as `(action, that name)` and passes the reserved-map guard on that name:
  reads — `QuerySubscribe`, `Search`, `SearchSubscribe`, `HybridSearch`, `HybridSearchSubscribe`,
  `VectorSearch`, `SyncInit`, `MerkleReqBucket`, `ORMapSyncInit`, `ORMapMerkleReqBucket`,
  `ORMapDiffRequest`, `JournalRead` / `JournalSubscribe` / `ListResolvers` when they name a map,
  `TopicSubscribe` (topic), `CounterRequest` (counter name); writes — `ClientOp`, `OpBatch` (every op), `ORMapPushDiff`,
  `EntryProcess`, `EntryProcessBatch`, `RegisterResolver`, `UnregisterResolver`, `TopicPublish`
  (topic), `CounterSync` (counter name). A write that names keys is evaluated once per key it
  writes — the key of a `ClientOp`, of every op of an `OpBatch`, of every entry of an
  `ORMapPushDiff`, of an `EntryProcess`, every key of an `EntryProcessBatch` — and one denied key
  refuses the whole operation under the map of that op, but for an `ORMapPushDiff`, which loses the
  entries of the denied keys and only those (TG-AUTHZ-004); a write that names no key, and every
  read, is evaluated with no key (TG-AUTHZ-004). An LWW or OR-Map remove is classified as a
  write; no production path evaluates `remove` (tracked, TODO-1043). (2) `JournalRead` and `JournalSubscribe` **without** a map
  are admitted, and the journal keeps every event of a map the principal may not read: a read
  filters before its page limit, so `has_more` and the page count only visible events; a live
  subscription is checked per event at delivery, with the principal it was made with and the
  policy in force at that moment. (3) An event of a reserved map (`_topgun_*`, `__topgun_*`)
  reaches no client by read or by subscription, also under NO_AUTH. (4) A subscription belongs
  to the connection that made it: the query, search, hybrid-search and journal registries are
  keyed by (connection, client-chosen id), so a connection choosing an id another connection
  already uses gets a subscription of its own, and an unsubscribe removes only the caller's own
  subscription of that id — another connection's, or none, is a no-op with the same empty answer.
  (5) A lock is released only by the connection holding it, with its fencing token; another
  connection, or a caller with no connection, gets the same `success: false` as a wrong token.
  (6) A live data event (`ServerEvent`) of a map reaches only the map's receivers — the connections
  holding a query subscription on that map and its followers (`TG-SYNC-006`), whose `QuerySubscribe`,
  `SyncInit` or `ORMapSyncInit` was authorized as a read of it when made; a refused one enters
  nobody — and never the connection that wrote it: the CRDT write path and the OR-Map push-diff path both send through
  `broadcast_server_event`. Not a live event, though the same frame: the `OR_REMOVE` that answers a
  connection's accepted add (`TG-OR-009` (e)). It goes to the sender of an admitted write only and
  carries nothing but the map, key and tag of that write; whether the principal may read the key is
  not asked, and the tag need not be the principal's own. So a principal that may write a key and
  not read it can learn, by sending adds, whether a tag it names is live, removed or absent there.
  It learns no value, no key, no map name and no tag it did not name itself; a key it may not write
  and a map of another tenant are refused before the slot is looked at. A tag holds the adding
  device's node id, by default a random UUID, so tags cannot be enumerated without it; to a
  principal that knows a node id, or where the application sets guessable ones, the search over
  `millis:counter` is limited only by the op budget (`TG-RATE-002`). The one message sent to every
  client connection is the partition map, which carries no data of any map.
- **Exemptions, each with its reason** (the bypass group, `(None, "")`):
  - `Ping`, `PartitionMapRequest` — carry no data of any map; cluster routing under NO_AUTH depends
    on them.
  - `GarbageCollect` — not decoded from any client message; only the server issues it.
  - `ExpireRecord` — server-built by the expiry sweep, never classified from a client message
    (`System` origin); exempt from policy, tenant and map-name checks (TG-TTL-002).
  - `QueryUnsubscribe`, `SearchUnsubscribe`, `HybridSearchUnsubscribe`, `JournalUnsubscribe` —
    remove only the calling connection's subscription of that id (clause 4) and read nothing; the
    subscription was authorized when made.
  - `TopicUnsubscribe` — removes only the calling connection from the topic.
  - `LockRequest`, `LockRelease` — a lock name is not a map name and no policy names locks; a
    release is held to the lock's holder and fencing token (clause 5).
  - `QuerySyncInit` — a no-op stub; it reads nothing. `SqlQuery` is classified as a read of the
    empty name, so with tenancy off an allow on `*` admits it across every map (tracked, TODO-444);
    with tenancy on it is refused (TG-TEN-001).
- **Stated limits:** locks have no namespace in the policies, so with tenancy off `LockRequest` may
  name any lock (with tenancy on, a lock name is held to the tenant prefix, TG-TEN-001); a check by
  lock name would refuse clients whose policies name only maps. A connection that
  reconnects is a new holder: its old lock is freed by the disconnect cleanup or its TTL, not
  released by the new connection. A subscription that names a map (`QuerySubscribe`, `SearchSubscribe`,
  `HybridSearchSubscribe`, `JournalSubscribe`, `TopicSubscribe`, and the follower a `SyncInit` or an
  `ORMapSyncInit` enters, `TG-SYNC-006`) is authorized when it is made; a later policy change does not
  revoke it, so the connection keeps getting what it subscribed to until it ends (TODO-1283). Record-level policy conditions are evaluated against no
  record on every read path — `Search`, `VectorSearch` and the journal alike — so a comparison with
  `data` is unknown there (`TG-AUTHZ-003`): it filters nothing and opens nothing. The resolver list is always empty, so
  `ListResolvers` without a map has nothing to filter. The journal decides without waiting
  (`PolicyEvaluator::may_read_now`); a policy store that cannot answer at once denies. A journal
  read or subscription without a map withholds events of unreadable maps but not their sequence
  numbers, so the gaps in the sequence show that, and when, such events were written.
- **Maintaining code:** `service/middleware/authorization.rs` `classify_operation`,
  `extract_targets`, `reserved_target_map_name`; `service/domain/journal.rs` `JournalStore::read` and
  `subscribers_for`, `subscribe`, `unsubscribe`; `service/domain/query.rs` `QueryRegistry`;
  `service/domain/search/registry.rs` `SubscriptionRegistry`;
  `service/domain/coordination_lock.rs` `LockRegistry::release`; `service/domain/crdt.rs`
  `broadcast_server_event` and its callers in `crdt.rs` and `sync.rs`
  (`handle_ormap_push_diff`); `service/policy/mod.rs`
  `may_read_now`; the journal is given the evaluator in `bin/topgun_server.rs` `build_services`.
- **Enforcing test:** `vector_search_is_held_to_the_read_policy_of_its_map`,
  `resolver_operations_are_held_to_the_policy_of_their_map`,
  `topic_subscribe_is_held_to_the_read_policy_of_its_topic`,
  `journal_operations_naming_a_map_are_held_to_its_read_policy`,
  `newly_scoped_operations_cannot_name_a_reserved_map_under_no_auth`,
  `journal_read_without_a_map_returns_only_readable_maps`,
  `journal_subscription_without_a_map_is_delivered_only_readable_maps`,
  `reserved_map_events_reach_no_client_under_no_auth` and
  `counter_request_is_held_to_the_read_policy_of_its_counter` and
  `key_pattern_is_checked_against_every_key_an_operation_writes`, in `authorization.rs`'s test
  module; `a_connection_cannot_remove_another_connections_query_subscription` and
  `connections_choosing_the_same_query_id_keep_separate_subscriptions` (`query.rs`),
  `search_subscriptions_are_owned_by_the_connection_that_made_them` (`search/mod.rs`),
  `subscriptions_with_the_same_id_on_two_connections_are_separate` (`journal.rs`),
  `lock_release_by_a_connection_that_does_not_hold_it_keeps_the_lock` (`coordination.rs`),
  `ormap_push_diff_event_reaches_only_the_maps_subscribers` (`sync.rs`);
  `classify_never_yields_expire_record` and
  `expire_record_reaches_the_handler_through_the_dispatcher_and_authorization` (`expiry.rs`); at the wire,
  `tests/integration-rust/journal.test.ts` and the `OR_ADD via ORMAP_PUSH_DIFF` case of
  `tests/integration-rust/crdt-ormap.test.ts`.
- **Violation consequence:** a client reads or changes data of a map the policy denies it — every
  mutation of every map through the journal, a denied map's vectors, its resolvers, a denied
  counter — or takes another client's lock away, or stops or takes over another client's live
  subscription, or receives the records written to a map it neither queries nor follows.
- **Discovered by:** the TODO-859/861 research; TODO-876; TODO-879; TODO-882.
- **Status:** decided, **enforced**.

### TG-AUTHZ-002: A permission-policy condition's `auth` reference is answered only by the authenticated principal

- **Scope:** permission-policy conditions as `PolicyEvaluator::evaluate` decides them (every write
  and read authorization, `may_read_now`, the HTTP `/sync` path and the event journal go through
  it), whether the condition was stored from `conditionExpr`, sent as a JSON `condition`, or
  stored before this rule. **Excluded:** query predicates (`evaluate_predicate`), where `auth.…`
  is a record path, as in the client's local evaluation.
- **Statement:** in a policy condition, a leaf attribute or `value_ref` `auth` or `auth.…` resolves
  only from the authenticated principal (`{id, roles, kind}`, and `tenant` for a principal that
  carries one); the record is never consulted for it. A
  reference that does not resolve there — no principal, or a field it does not carry — makes its
  leaf (other than `IsNull` / `IsNotNull`) unknown, and the condition is decided in three-valued
  logic with unknown counting as not matching for an allow and as matching for a deny (`Not`
  flips it). This is a sound over-approximation of Kleene evaluation — a leaf with an unresolved
  `auth` reference is unknown even where the record side alone would be false — and it never fails
  open. `conditionExpr` refuses a field reference `data.auth…` or `data.resource…` on either side.
- **Stated limits:** the principal carries only `id`, `roles`, `kind` (`"user"` or `"guest"`)
  and, when it has one, `tenant`, so every other `auth.…` field — `tenant` of a principal without
  one included — is unknown (an allow on it never matches, a deny on it always applies). A stored condition whose
  compared field was a record field named `auth` now names the principal. In a JSON condition, whose
  comparisons are validated (TG-AUTHZ-003), a `valueRef` `data.auth.…` is accepted and still reads the
  record.
- **Maintaining code:** `service/domain/predicate.rs` `evaluate_policy_condition`,
  `evaluate_scoped`, `evaluate_leaf`; `service/policy/mod.rs` `PolicyEvaluator::evaluate`;
  `service/policy/expr_parser.rs` `refuse_reserved_record_field`.
- **Enforcing test:** `policy_auth_attributes_read_the_principal_not_the_record`
  (`predicate.rs`), `a_condition_needing_a_missing_principal_fails_closed` (`mod.rs`); also
  `auth_only_conditions_without_a_record_decide_from_the_principal`,
  `stored_auth_literal_condition_reads_the_principal`, `a_record_field_named_auth_is_refused`,
  `policy_verdict_is_invariant_under_record_fields_named_auth` (`predicate.rs`, generated, fixed
  seed; Shown red on the tree that reads a field the principal lacks from the record's `auth`, on
  the tree that takes bare `auth` as null only when the record has no `auth` either, and on the
  tree that reads `auth.…` from the record when there is no principal),
  `a_field_the_principal_lacks_is_null_whatever_the_record_holds_under_auth` (Shown red on the
  tree that reads a field the principal lacks from the record's `auth`),
  `no_principal_is_null_auth_whatever_the_record_holds_under_auth` (Shown red on the tree that
  takes bare `auth` as null only when the record has no `auth` either),
  `no_principal_makes_every_auth_field_null_whatever_the_record_holds` (Shown red on the tree
  that reads `auth.…` from the record when there is no principal) (`predicate.rs`), and at the
  wire the forged-`auth` case of `tests/integration-rust/rbac.test.ts`.
- **Violation consequence:** a writer satisfies an allow written for another caller, or escapes a
  deny, by putting an `auth` object in its value or leaving it out; a deny that needs the caller
  stops applying to an anonymous one.
- **Status:** decided, **enforced**.


### TG-AUTHZ-003: A policy placeholder matches only the principal's own whole segment, and a condition reference the server does not know and a malformed condition fail closed

- **Scope:** permission policies as `PolicyEvaluator::evaluate_key` decides them (every path of
  TG-AUTHZ-002), their upsert (`create_policy`) and their load from the durable store.
  **Excluded:** query predicates (`evaluate_predicate`), where `resource.…` is a record path.
- **Statement:** (1) In `mapPattern` (segments split at `.`) and `keyPattern` (split at `:`), a
  whole segment `{auth.id}` or `{auth.tenant}` matches the input segment at its position only when
  the principal's value is fillable — a principal is present, the value is present, non-empty and
  free of the pattern's separator — and byte-equal to that segment; a `*` in the value is a
  literal, and the value is never interpolated into the pattern and re-globbed. `{auth.tenant}` is
  filled from the principal's tenant, never from the evaluated name. A `mapPattern` that is a
  lone `*` matches every map name, and a `keyPattern` that is a lone `*` every key of an
  operation that has one, whatever their segments. (2) A placeholder that is not
  fillable never widens an allow and never narrows a deny: an allow does not match; a deny's map
  segment matches as one `*`; a deny's `keyPattern` applies to every key. The first time a policy
  meets one in the process it logs one `WARN` naming the policy and the placeholder. (3) The
  stores pre-filter candidates with every placeholder as one `*`, a superset of the exact match.
  (4) In a condition, `resource.map` / `resource.key` (attribute, `value_ref` or null check) name
  the evaluated map and key, never a record field. A leaf is unknown, in the three-valued logic of
  TG-AUTHZ-002, when its `value_ref` names a namespace other than `auth`, `data` and `resource`,
  when it names bare `resource` or a `resource` field other than `map` and `key` (`resource.to`
  is reserved), or when it names `resource.key` on an operation with no key (a null check there
  is definitive: the key is null). A **malformed** node is unknown too, decided from the node alone
  and before the record is read: a comparison without a `value` and a `valueRef` (JSON `null` is no
  value), or whose `value` has a kind the operator cannot use — for an order neither a number nor a
  text, for `in` a list of nulls only, for `between` not two numbers or two texts, for `startsWith`
  and `endsWith` not a text, for `regex` and `like` not a text or one that does not compile; a
  comparison or a null check with no attribute or an empty one; an `and` or `or` without
  `children`; a `not` with other than one child. A `value` beside a `valueRef` is not judged. What a
  `valueRef` names keeps its answer whatever its kind, except that for `regex` and `like` a text that
  does not compile or passes a limit of one pattern in `TG-PRED-001` (e) (8 KiB long, 2 MiB compiled)
  makes the leaf unknown, also before the attribute is read, and so does a text of the record for which compiled size times length is above 4 GiB, judged for each leaf
  and not for the condition. A well-formed
  comparison that nothing meets (`in []`, a range upside down) is false. The kinds of the caller and
  the resource are known, and a comparison with a kind they never have is malformed as well.
  *`auth.roles`, a list of texts:* on the left it takes with `eq` and `neq` a literal list of texts,
  with `in` a text, a list that is empty or holds a list of texts (an empty one included), or a
  reference other than `data.…`, because a list in the record would be searched for the whole list of
  roles, with `containsAll` a text, a list of texts or a reference, with `containsAny` a text, a list
  that is empty or holds a text, or a reference, and with any other operator nothing; as a `valueRef` it stands only in `in`, `containsAll`
  and `containsAny`, and not in `in` with itself on the left. *`auth.id`, `auth.kind`, `auth.tenant`,
  `resource.map` and `resource.key`, texts:* on the left they take with `in` a list that is empty or
  holds a text, `auth.roles` or `data.…`, with `between` two texts or `data.…`, with `containsAll` and
  `containsAny` nothing, and with any other operator a text or a reference; as a `valueRef` they stand
  in every operator but `between`. *Bare `auth`* on either side, *and bare `data` as a `valueRef`,* are
  the whole caller and the whole record and no side of a comparison. Only the kind is judged:
  `auth.kind == 'admin'` holds for nobody and is well-formed. An order between `auth.…` on the left and
  `data.…` on the right of a `conditionExpr` is stored with its sides swapped and its operator turned,
  so it means what is written, and `auth.roles contains data.x` is stored as `data.x in auth.roles`.
  *A record field* is an attribute that is not empty and is not `auth`, `auth.…`, `resource` or
  `resource.…` (so `data.author` is one), or a `valueRef` `data` or `data.…`. Where an operation does not
  show its record, a comparison with a record field and a null check on one are unknown, decided before
  the rest of the leaf. No record is shown by: every read, the journal's per event included; an OR add
  and an entry of an `ORMapPushDiff`; an entry processor; a topic message, a counter update and a resolver
  registration. A single write is shown by the class the CRDT service applies it as (`classify_op`),
  whatever else the message holds: a put shows its value, or a record without fields when the value is
  null or there is none; a remove and an OR remove show a record without fields. A put is judged once,
  on the value as sent. If a policy on the action whose map pattern matches has a condition that names a
  record field, a put is refused, whatever the effect of that policy, when its value holds at any depth a
  field name twice, a field name that is no text, an extension value, or an integer above 2^63-1: the
  condition, the store and a client can each read such a value differently, and the client chooses the
  bytes. Any other value says the same to all of them, but for the two limits of the client's decoder
  below, because an object or a list equals one of the same content, whatever the order of the names. A record that lacks the field
  is shown: a comparison with the field is false there, `neq` too, and `isNull` true.
  (5) Upsert refuses (400, naming the field) a brace outside a
  whole placeholder, an unknown placeholder, a partial-star segment, `{auth.tenant}` while
  tenancy is off, and a condition reference that is unknown whatever the resource: a `value_ref`
  in a namespace other than `auth`, `data` and `resource`, bare `resource`, and a `resource`
  field other than `map` and `key`. `resource.key` is accepted: it is unknown only when an
  operation with no key is evaluated. It refuses a malformed node at any depth, and an `and` or `or`
  with an empty list, in one line with the policy's id, the path in the tree, the operator, the
  attribute, the value and the reason; a `conditionExpr` with more than 64 `!` and `(` open at the same
  time, before the parser goes deeper (the decoder limits a JSON condition to 63 nested nodes), so no
  accepted condition is deeper than the store reads back; a condition that names a record field at any
  depth on a policy for `read`, `all` or `remove`, in such a line with what to write instead, after the
  malformed nodes; a `conditionExpr` with a character the parser
  does not know anywhere, so nothing after it is dropped; and a request with a field it does not know (422, naming it),
  which could be a misspelt `condition`. (6) A policy that uses a
  placeholder or a `keyPattern` is persisted with `scopedMapPattern` instead of `mapPattern`, so
  binaries built before it refuse the store at start rather than widen the policy; a plain policy
  keeps the earlier bytes. A stored plain row whose `mapPattern` has a brace, and a stored row the
  pattern grammar or the `keyPattern` rule refuses, stop the start. A stored condition whose
  meaning this rule changes loads with one startup `WARN` naming the policy and the reference; one
  with a malformed node loads with one that names the first such node, and an `and` or `or` with an
  empty list keeps its answer (true, false) and is named by one of its own. A stored policy for `read`,
  `all` or `remove` that names a record field loads and is named by one too. When a deny for `write`
  applies to an operation that shows no record and would not apply to a record without fields, the server
  names the policy and the map in one `WARN` per policy and process.
- **Stated limits:** an id with a `.` (`a.b`) never fills a map placeholder, so a deny
  `t.{auth.id}.secret` covers `t.x.secret` but not that principal's own `t.a.b.secret`; an id with
  a `:` never fills a key placeholder, and one outside the topic charset never fills a topic
  placeholder. A stored `{auth.tenant}` policy loads with tenancy off and is unfilled for every
  principal without a tenant. A record field named
  `resource` cannot be referenced from a `conditionExpr`. A pattern that a `valueRef` takes from a
  record or from `resource.key` is a client's: it is compiled at each evaluation, which can cost
  tens of milliseconds, and nothing is logged for one that does not compile. A pattern written in the
  policy itself may need 10 MiB and has no limit of compiled size times length of the text: what it costs
  at each write is the administrator's to choose. The kind of a record
  field is not known at upsert and its author chooses it: `!(auth.id == data.blocked)` holds where
  `blocked` is a number. An order that an earlier version stored with `auth.…` written on the left of
  `data.…` keeps its reversed meaning and is not found. A stored condition is not measured: one nested
  deeper than the store reads (some 500 nodes) stops the start. A condition sees the record that is
  written and never the stored one, so it protects no stored record from being overwritten or removed:
  whoever passes it with a record without fields may also write `{}` under the key. The value of an OR
  add is not shown, so a deny on a record field refuses every add under its pattern that the rest of its
  condition does not rule out, and an allow on one alone admits none; an allow that no longer matches for that reason is not logged. The refusal
  of a value that can be read in two ways is per map and action: it holds for every key, also for one that
  the policy's `keyPattern` does not match, and is not logged. Without a condition on a record field such a
  value is accepted, and live queries, synced maps and the journal hand it out as sent while later queries
  and sync hand out what was stored (TODO-1227). The TypeScript client reads a field `__proto__` as
  `__proto_`, live and stored, and a condition sees the name that was sent. In a browser the client drops a
  U+FEFF at the start of a text or name longer than 64 bytes, live and stored; the condition and the store
  keep it (TODO-1238). Single-node only.
- **Maintaining code:** `service/policy/mod.rs` `split_pattern`, `resolve_pattern`,
  `glob_matches`, `validate_policy`, `map_applies`, `key_applies`, `StoredPolicy` and its
  conversions, `condition_meaning_change`, `find_node`, `condition_warnings`, `unseen_record_field`,
  `MapRules::decide`, `one_reading`, `log_unseen`; `service/middleware/authorization.rs` `extract_op_data`;
  `service/domain/crdt.rs` `classify_op`; `service/domain/predicate.rs`
  `evaluate_policy_condition_on`, `names_record_field`, `same_content`, `malformed`, `wrong_kind`, `evaluate_scoped`, `evaluate_leaf`,
  `evaluate_null_check`, `resource_field`, `Patterns`; `service/policy/expr_parser.rs` `MAX_DEPTH`,
  `open_level`, `build_comparison_node`, `build_contains_node`;
  `network/handlers/admin.rs` `create_policy`, `admin_types.rs` `CreatePolicyRequest`.
- **Enforcing test:** `placeholder_segment_matches_only_the_principals_own_whole_segment`,
  `unfilled_placeholder_never_widens_an_allow_and_narrows_no_deny`,
  `unfilled_placeholder_logs_once_per_policy`, `tenant_placeholder_is_filled_from_the_principal_not_the_name`,
  `a_condition_on_an_unknown_namespace_fails_closed`, `auth_value_carries_tenant`,
  `guest_kind_reaches_policy_conditions`,
  `scoped_policies_are_unreadable_to_older_binaries_and_plain_ones_unchanged`,
  `stored_conditions_on_unknown_namespaces_load_with_one_warning`,
  `lone_star_key_pattern_matches_every_key_of_an_operation_with_a_key` (the lone-`*` rule of
  clause (1); Shown red on the tree that matches a lone-`*` `keyPattern` as one segment),
  `placeholder_matching_agrees_with_a_segment_reference` (generated, fixed seed; Shown red on the
  tree that compares a filled segment ignoring ASCII case, on the tree that reads a filled `**`
  as zero or more segments, and on the tree that fills a missing tenant from the principal's id),
  `a_filled_placeholder_matches_its_value_case_sensitively` (Shown red on the tree that compares
  a filled segment ignoring ASCII case), `a_filled_double_star_tenant_is_a_literal_segment`
  (Shown red on the tree that reads a filled `**` as zero or more segments),
  `a_missing_tenant_is_not_filled_from_the_principal_id` (Shown red on the tree that fills a
  missing tenant from the principal's id) (`mod.rs`);
  `policy_resource_fields_read_the_resource_not_the_record` (`predicate.rs`);
  `policy_upsert_refuses_malformed_templates` (`admin.rs`); for malformed conditions
  `policy_conditions_keep_their_answers` (`agreement_tests.rs`),
  `a_malformed_node_never_decides_for_access` (`predicate.rs`, generated, fixed seed; Shown red on
  the tree without the rule and on the tree where `Not` does not flip `unknown`),
  `a_malformed_condition_opens_nothing`, `a_stored_malformed_condition_loads_with_a_warning`,
  `a_literal_pattern_of_a_policy_is_compiled_once` (`mod.rs`),
  `the_store_of_patterns_displaces_one_for_one` (`predicate.rs`),
  `policy_upsert_refuses_a_malformed_condition` and
  `a_policy_with_an_unknown_field_is_refused_by_name` (`admin.rs`); for the kinds of the caller and the
  resource `comparisons_with_the_caller_are_judged_by_kind` (`agreement_tests.rs`; Shown red on the
  trees that let `in` with a list of texts, with a list of numbers in a list or with a record field pass
  for `auth.roles`, refuse `containsAny` with a mixed
  list, do not judge a `valueRef`, forget `resource.key`, and let a bare `data` pass),
  `a_malformed_condition_opens_nothing` (Shown red on the tree where such a comparison is false) and
  `policy_upsert_refuses_a_comparison_with_another_kind` (`admin.rs`); for record fields
  `without_a_record_a_record_field_is_unknown` (`agreement_tests.rs`),
  `a_record_that_is_not_shown_never_decides_for_access` (`predicate.rs`, generated, fixed seed),
  `a_record_that_is_not_shown_opens_nothing` and `a_put_that_can_be_read_in_two_ways_is_refused`
  (`authorization.rs`), `what_a_condition_judges_is_what_the_service_stores` (`crdt.rs`, generated, fixed
  seed), `a_stored_condition_on_a_record_field_loads_with_a_warning` and
  `a_deny_that_cannot_see_the_record_says_so_once` (`mod.rs`) and
  `policy_upsert_takes_record_fields_for_writes_only` (`admin.rs`), each shown red on the tree before the
  rule; for the parser
  `auth_roles_contains_asks_for_a_role` (Shown red on the tree that keeps the sides of
  `auth.roles contains data.x`), `an_order_means_what_is_written_on_either_side`,
  `an_expression_nests_64_levels_and_no_more`, `a_million_nested_signs_are_refused`,
  `an_expression_is_read_to_its_end` (Shown red on the tree that ends at such a character) and
  `an_error_text_cuts_no_character` (`expr_parser.rs`), `the_deepest_condition_survives_a_restart`
  (`durable.rs`) and `a_json_condition_nests_63_levels_and_no_more` (`admin.rs`); at the wire
  `tests/integration-rust/rbac.test.ts` (a malformed condition, an unknown field, a role, a record
  field, and a live query that is never shown a refused value),
  `tests/integration-rust/policy-templating.test.ts` and, two-binary,
  `tests/integration-rust/policy-rollback.test.ts`.
- **Violation consequence:** a visitor reads or writes another visitor's or another tenant's map
  or topic; a policy that cannot be filled grants access or stops denying; a typo in a condition
  opens a map to everybody under `not`, or silences a deny; a condition on a record field opens a whole
  map to readers, or a write goes past it; a forged record field
  `resource` decides a condition; an older binary reads a templated policy as a literal and
  serves wider access than was stored.
- **Status:** decided, **enforced**.

### TG-AUTHZ-004: A `keyPattern` is checked against every key a write names

- **Scope:** write rules with a `keyPattern`, on the operation pipeline and HTTP `/sync`
  (TG-AUTHZ-001).
- **Statement:** a `keyPattern` is accepted only on a `write` rule (upsert refuses it on `read`,
  `remove` and `all`, and an empty one). Every key a write names (TG-AUTHZ-001 clause 1) is
  evaluated on its own against the rules of its map; a key a rule's `keyPattern` does not match is
  not covered by that rule (a value that can be read in two ways is refused for every key,
  TG-AUTHZ-003 (4)), and one denied key refuses the whole operation. An `ORMapPushDiff` is
  the exception: the domain service receives exactly the entries whose key the rules allow, in
  their order, and never learns of the others; with none left it is refused and the service is not
  called. The verdict on a key is that of an OR add on it. The rules of the map are read once for the
  push, so a read that fails denies all of it. The sender is not told; the denied entries count in
  `topgun_or_push_entries_refused_total{reason="policy"}`. The checks of the map's name (reserved,
  admissible, the tenant's) and a policy gate that fails refuse the push whole. A write that names no
  key (`CounterSync`, `TopicPublish`, `RegisterResolver`, `UnregisterResolver`, an
  `ORMapPushDiff` or `EntryProcessBatch` with no entries) is evaluated with none: an allow with a
  `keyPattern` does not match it and a deny with one applies.
- **Stated limits:** removes are evaluated as writes, so a write rule's `keyPattern` governs them
  and no `remove` rule may carry one (TODO-1043). The judging of a push waits only where the policy
  store does, and the stores of the server do not: the time limit does not cut it. Past it, a push
  the limit cuts loses its other entries until the next connection (TG-MRK-002, TG-WB-012, TODO-981).
- **Maintaining code:** `service/middleware/authorization.rs` `extract_targets`,
  `evaluate_and_dispatch`, `admit_push`; `service/policy/mod.rs` `PolicyEvaluator::evaluate_key`,
  `PolicyEvaluator::rules_for`, `MapRules::decide`, `map_applies`, `key_applies`, `validate_policy`.
- **Enforcing test:** `key_pattern_is_checked_against_every_key_an_operation_writes`,
  `a_push_reaches_the_service_without_its_denied_entries` and
  `a_late_call_that_panics_or_is_cut_blocks_no_later_operation` (`authorization.rs`),
  `unfilled_key_pattern_in_a_deny_denies_every_key` and
  `rules_read_once_decide_every_key_on_its_own` (`mod.rs`),
  `policy_list_returns_key_pattern` (`admin.rs`); at the wire the forged-`ownerId` case of
  `tests/integration-rust/policy-templating.test.ts` and, for a push,
  `a record the policy refuses does not hold back the others` and
  `a push is answered with nothing, whatever becomes of its entries`
  (`tests/integration-rust/or-walk-repair.test.ts`).
- **Violation consequence:** a visitor overwrites another visitor's key by forging ownership in
  the value, or a batch smuggles a foreign key behind an own one.
- **Status:** decided, **enforced**.

### TG-AUTHZ-005: The policy bypass is granted only to a user principal whose subject is on the server's admin list

- **Scope:** `PolicyEvaluator::evaluate_key` (every path of TG-AUTHZ-002), for a principal from a
  client token (WebSocket handshake or HTTP `/sync`, one path: `AuthHandler::verify_token`).
  **Excluded:** the admin HTTP API, which admits a token by its `admin` role and refuses a guest
  token (`AdminClaims`).
- **Statement:** a principal skips policy evaluation only when its kind is `User` and its subject
  (`Principal.id`) is in the server-configured `TOPGUN_ADMIN_SUBJECTS` set. A role claim, `admin`
  included, never grants it. A principal of kind `Guest` — a token whose `TOPGUN_GUEST_CLAIM`
  claim is `true` — is evaluated against the policies whatever its subject. The kind is fixed when
  the token is verified: the guest claim is `true` (guest), absent or `false` (user), and any other
  value refuses the token before the custom validator runs; with `TOPGUN_GUEST_CLAIM` unset every
  token is a user.
- **Stated limits:** the admin HTTP API refuses a token whose guest claim is `true` (403) or not a
  boolean (401) before it checks the `admin` role, so a guest never enters it; the binaries before
  that refusal admitted a guest token carrying the role. Binaries before guest principals ignore
  `TOPGUN_GUEST_CLAIM`, so after a rollback a guest is a user there. With no policy ever
  configured every operation is allowed, guests included. Single-node only.
- **Maintaining code:** `service/policy/mod.rs` `PolicyEvaluator::evaluate_key`;
  `network/handlers/auth.rs` `AuthHandler::verify_token`; `bin/topgun_server.rs`
  `guest_claim_from_env`.
- **Enforcing test:** `admin_bypass_applies_only_to_users`, `allow_listed_subject_bypasses_policies`,
  `admin_role_claim_alone_does_not_bypass`, `admin_subject_match_is_by_id_not_role` (`mod.rs`);
  `guest_claim_decides_kind_and_refuses_non_booleans` (`auth.rs`);
  `the_admin_api_refuses_guest_tokens` (`admin_auth.rs`).
- **Violation consequence:** a visitor whose backend-minted `sub` collides with an admin subject,
  or who claims the `admin` role, reads and writes every map of the node.
- **Status:** decided, **enforced**.

### TG-AUTH-001: A connection's principal never changes, and the connection closes when its token expires

- **Scope:** an authenticated client WebSocket connection on a server with a JWT secret
  (`handle_socket`), from its handshake `AUTH` to its end. **Excluded:** connections on a NO_AUTH
  server (no token, no deadline; an `AUTH` frame there is dropped as before); HTTP `/sync`, which
  verifies the token on every request and answers a refused one 401 (`TG-AUTH-003`); cluster peer
  connections.
- **Statement:** a connection's principal (tenant, id, set of roles, kind) is fixed by its handshake
  and never replaced. With `TOPGUN_CLOSE_ON_TOKEN_EXPIRY` on (the default, also for an embedder's
  `NetworkConfig`) the connection holds a deadline at its token's `exp` plus `jwt_clock_skew_secs`;
  at the deadline the server queues `AUTH_FAIL` with `code` 4401 and then a Close frame, counts the
  close in `topgun_ws_token_expiry_closes_total` and ends the connection. A top-level `AUTH` on the
  connection is verified as the handshake's is, whether or not the closing is on: a token for the
  same tenant, id, kind and set of roles (order and duplicates ignored) moves the deadline to its
  own `exp` plus the leeway, also when that is earlier, and is answered `AUTH_ACK` naming the bound
  device and no `deviceToken`; any other outcome queues `AUTH_FAIL` (4409 another principal, 4401
  expired, no code for any other refusal) and a Close frame and ends the connection. An `AUTH`
  inside a `BATCH` envelope is refused by dispatch and changes nothing. A handshake refused for an
  expired token carries 4401. An `exp` whose deadline overflows, or does not fit the timer, leaves
  the connection without a deadline; nothing panics.
- **Stated limits:** the `AUTH_FAIL` and the Close frame are queued without waiting, so on a full
  outbound channel they are dropped and the client sees only the socket close. Until the leeway
  runs out the connection receives live events and its operations are served, and operations
  dispatched before the deadline finish after it. The deadline is computed once, as `exp + leeway`
  minus the wall clock, onto the monotonic clock; a later wall-clock step is not followed, and a
  client clock behind the server's by more than the leeway is refused at the handshake (4401). A
  refresh is verified inline in the read loop, custom validator included, so a validator that hangs
  stalls that connection's reads and its deadline. A refresh is charged one op against the
  connection's rate limit; one dropped with the 429 error must be sent again before the deadline.
  A presented `deviceToken` on a refresh is ignored. An embedder that does not call
  `register_token_expiry_metrics` gets the counter on the first close. Single-node only.
- **Maintaining code:** `network/handlers/websocket.rs` `handle_socket`, `expiry_deadline`,
  `refresh_principal`, `refuse_and_close`, `register_token_expiry_metrics`;
  `network/handlers/auth.rs` `AuthHandler::verify_token_with_expiry`, `AuthHandler::handle_auth`;
  `bin/topgun_server.rs` `close_on_token_expiry_from_env`.
- **Enforcing test:** `expiry_deadline_saturates_instead_of_panicking`,
  `in_band_refresh_extends_only_the_same_principal`,
  `a_token_that_expires_while_its_connection_waits_for_a_permit_closes_it` (`websocket.rs`);
  `expired_token_rejected` (`auth.rs`); `close_on_token_expiry_unknown_empty_or_not_unicode_is_fatal` (`topgun_server.rs`);
  `tests/integration-rust/token-expiry.test.ts` "an expired socket is closed with 4401", "the
  closing can be turned off", "a refresh with changed roles closes the socket", "an AUTH on a
  NO_AUTH server is ignored".
- **Violation consequence:** an expired or revoked token keeps reading live data and writing for as
  long as its socket stays open, or a refresh swaps in another identity or more roles on a
  connection whose subscriptions and device were bound to the first.
- **Status:** decided, **enforced**.

### TG-AUTH-002: A guest's device credential is never stored

- **Scope:** the device-identity binding of the WebSocket handshake (`bind_device_identity`, from
  the JWT `AUTH` and from `DEVICE_HELLO`) for a principal of kind `Guest` (TG-AUTHZ-005), on a
  server with a store; a server without one binds no device, for guests as for everyone.
- **Statement:** a guest's device credential is `<deviceId>.<64 lowercase hex>`, the same shape as
  a user's. The hex is HMAC-SHA-256 under a 32-byte key drawn once per process, never persisted or
  logged, over a length-prefixed encoding of (tenant or none, kind, subject, `deviceId`). A
  presented credential re-binds its `deviceId` only when that MAC verifies (in constant time);
  otherwise a new credential is minted, and the binding never fails authentication. The guest
  credential check (`guest_present_or_mint`) never calls the data store, so it writes no row to
  `_topgun_device_credentials`. A credential re-binds only under the tenant, kind and subject it
  was minted for: a guest credential presented by a guest of another tenant with the same `sub`, or
  by a user, and a user credential presented by a guest, each mint fresh.
- **Stated limits:** the credential lives as long as the server process: after a restart every
  guest credential fails and the guest gets a new `deviceId`. Takeover, frontier rehydration and
  the `AUTH_ACK` are as for users, and a guest's confirmed-apply cursor rows are still durable
  (TODO-1044). A token that was a user before it carried the guest claim keeps its old credential
  row, unreferenced. Single-node only.
- **Maintaining code:** `network/device_identity.rs` `guest_present_or_mint`, `guest_mac`,
  `guest_credential_key`; `network/handlers/websocket.rs` `bind_device_identity`.
- **Enforcing test:** `guest_credential_is_stateless_and_rebinds_only_in_its_process`
  (`device_identity.rs`); `guest_auth_writes_no_device_credential_row` (`websocket.rs`);
  `tests/integration-rust/guest-principal.test.ts` "guest device identity lives as long as the
  server process".
- **Violation consequence:** every page view of a visitor without storage writes a durable row that
  is never reclaimed, or one visitor's credential re-binds under another tenant or kind and takes
  over its device identity.
- **Status:** decided, **enforced**.

### TG-AUTH-003: With a secret, `POST /sync` serves only a request whose token verifies

- **Scope:** `http_sync_handler`, the handler of `POST /sync`, in the server binary and in every
  router an embedder builds with it. **Excluded:** a server without a secret (`TOPGUN_NO_AUTH`),
  where the caller is anonymous whatever header it sends, unless the embedder set `require_auth`.
- **Statement:** when the state holds a `jwt_secret`, or `require_auth` is set, a request without a
  verified principal is answered HTTP 401 before its body is decoded, before the op budget is charged
  (`TG-RATE-002` (d)) and before anything is dispatched: nothing of it is applied, and no query of it
  reads a store. A missing header, a scheme other than `Bearer `, an unreadable token, one signed
  with another secret, one past its `exp` plus the leeway, and one that the `iss`, `aud`, `sub`,
  tenant, guest or `tg_link` rule or the custom validator refuses are one case. The token is
  verified as the WebSocket handshake verifies it. So an operation of origin
  `CallerOrigin::Anonymous` exists only without a secret, and policies are never asked about a caller
  whose token was refused.
- **Stated limits:** the body, at most 2 MiB, is received before the answer; a larger one is
  answered 413 with or without a token. The token's verification, custom validator included, is work
  before the refusal and is not charged. At `DEBUG` the server's log shows each 401, and the
  reason only when a token was read and refused. A request is checked once: one admitted just before its token expires is served to its end.
- **Maintaining code:** `network/handlers/http_sync.rs` `http_sync_handler`, `enforce_auth`,
  `ClientClaims`; `network/handlers/auth.rs` `AuthHandler::verify_token`.
- **Enforcing test:** `auth_missing_token_rejected_when_a_secret_is_set`,
  `a_secret_refuses_every_header_that_verifies_to_no_principal`,
  `a_secret_answers_401_before_the_decoding_and_any_charge`,
  `require_auth_without_a_secret_stays_401`,
  `http_tenancy_on_refuses_every_invalid_tenant_before_the_validator` (`http_sync.rs`);
  `an_anonymous_sync_request_is_keyed_by_its_address` (`tests/rate_limit_subject_integration.rs`);
  `tests/integration-rust/http-sync-auth.test.ts`, whose WebSocket reader finds no record of a
  refused request, without policies and with one that allows everything.
- **Violation consequence:** anyone who reaches the port reads and writes every map that no policy
  closes to a caller without a principal, while the WebSocket of the same server refuses them.
- **Status:** decided, **enforced**.

### TG-TEN-001: With tenancy on, a client reaches only the names its tenant owns

- **Scope:** the server binary's operation pipeline (which always installs the authorization layer,
  as in TG-AUTHZ-001), which the operations and the queries of HTTP `/sync` pass like a WebSocket's,
  and its event journal, with tenancy on
  (`TOPGUN_TENANT_CLAIM` set), for operations of origin `Client`, `HttpClient` or `Anonymous`.
  **Excluded:** trusted origins; a pipeline built without an evaluator (bench, an embedder's
  `NetworkModule`), which has no boundary even with `tenant_claim` set; the admin API, which is the
  cross-tenant operator plane and refuses tenant tokens.
- **Statement:** a tenant `t` owns a name `n` when `t` is non-empty and `n` starts with the bytes of
  `t` followed by `.` and at least one more byte (byte-wise, case-sensitive). With tenancy on, an
  operation reaches a domain service, and a journal event reaches a principal, only if the principal
  carries a tenant and every name the operation or event carries is owned by it: every op of an `OpBatch`, the map, topic or counter name the
  operation is authorized on, and a lock name. `SqlQuery` names no map it can be held to and is
  refused. The exemptions are exactly: `Ping`, `PartitionMapRequest`, `GarbageCollect`,
  `TopicUnsubscribe` and the `*Unsubscribe` family need no tenant; `QuerySyncInit` and
  `JournalRead` / `JournalSubscribe` / `ListResolvers` without a map need a tenant but are not
  name-checked — the journal then keeps every event of a map the tenant does not own, at read
  before the page limit and at live delivery, with or without a policy. Enforced before the
  policy gate: no policy, `AllowAll` gate or admin subject widens it. Tenancy off, it does not
  exist.
- **Stated limits:** a journal read or subscription without a map withholds other tenants' events
  but not their sequence numbers, so the gaps show when and how much other tenants write. A refusal
  on a single-message WebSocket path sends no frame (as in TG-NAME-002), except a refused
  `QUERY_SUB`, answered with one `QUERY_RESP { queryId, code: QUERY_FAILED }` whose text names no
  map and no tenant (`TG-LIVE-006`, over HTTP `/sync` with the query's item; at the wire,
  `tenant-delete.test.ts`), a refused search,
  answered with an error the same way (`TG-SRCH-001`), and a refused request of a map's sync walk,
  answered with an `ERROR` that repeats the map name the client sent (`TG-SYNC-006`). A refreshed token would
  carry no tenant and be refused (token refresh is not wired in production).
- **Maintaining code:** `service/middleware/authorization.rs` `tenant_violation` and its call in
  `call_with_principal`; `service/domain/journal.rs` `JournalStore::visible`;
  `network/handlers/http_sync.rs` `answer_query`, which hands the principal on; `service/policy/mod.rs`
  `PolicyEvaluator::with_tenancy` / `tenancy`; `bin/topgun_server.rs` sets `with_tenancy` from
  the value `NetworkConfig.tenant_claim` is built from; `topgun_core::types::tenant_owns`.
- **Enforcing test:** `a_tenant_reaches_only_its_own_resources_whatever_the_policy`,
  `a_tenant_is_admitted_the_operations_that_name_nothing`,
  `a_caller_without_a_tenant_is_refused_all_but_the_exempt_operations`,
  `ownership_is_a_case_sensitive_prefix_up_to_the_separator` and
  `with_tenancy_off_nothing_is_refused_by_tenant` (`authorization.rs`);
  `a_read_without_a_map_returns_only_the_tenants_events_and_pages_over_them` and
  `a_subscription_without_a_map_is_delivered_only_the_tenants_events` (`journal.rs`);
  `http_tenant_operations_on_another_tenants_map_are_refused_per_op`,
  `http_tenant_query_on_another_tenants_map_is_refused_whatever_the_policy` and
  `http_query_without_a_tenant_on_a_reserved_map_or_against_a_policy_is_refused` (`http_sync.rs`); at the wire,
  `tests/integration-rust/tenants.test.ts`.
- **Violation consequence:** a client of one tenant reads, writes or subscribes to another tenant's
  maps, topics, counters or locks, or reads their mutations through the journal.
- **Discovered by:** SPEC-398 (TODO-859), part SPEC-398a2.
- **Status:** decided, **enforced**.

### TG-TEN-002: A tenant drop deletes each owned map only after every write of it is durable, and nothing recreates it

- **Scope:** `WriteBehindDataStore::drop_tenant` over `EngineMapDataStore::drop_tenant`, and every
  write entry of the write-behind store (`add` / `add_with_witness`, `remove`, `add_backup`,
  `remove_backup`, `remove_all`), whatever the origin of the write. **Excluded:** the flush path, its
  retries, WAL recovery and boot seeding, which carry only writes accepted before the close.
- **Statement:** a drop of tenant `t` (refused, before anything is closed, unless `t` passes
  `check_tenant`; one at a time, a second call answers `Busy`; refused on a failed, broken or
  stopping store) closes `t`: from then on every write of a name `t` owns is refused at ingress, as
  a temporary error, before a WAL sequence is assigned — it creates no retry entry, moves no refusal
  age and holds no tombstone pruning. A write registers as in flight before it reads the close set
  (epoch counters, `SeqCst`) and leaves through a drop guard after its queue insert or inner-store
  call. The drop waits until every write that registered before it switched the epoch has left,
  snapshots each WAL partition's highest un-applied sequence `S_p` (frames an earlier process left
  un-applied included), and waits until no entry of an owned name is buffered and every partition's
  applied watermark (the WAL's copy: commits returned) is at least `S_p`; the `sync: true` inner
  drop that follows makes those commits durable. Only then does the inner drop remove each owned map's
  registry rows and records in one durable engine batch per map (`TG-ENG-005`). So no WAL frame and
  no buffered or in-flight write recreates an owned map — in the process, because the close stays
  for the rest of it once the inner drop has started, or after a restart, because every owned frame
  is at or below the durable watermark. A deadline (`TOPGUN_WRITEBEHIND_SHUTDOWN_TIMEOUT_MS`) in
  either wait, an error reading the WAL, or the cancellation of the call before the inner drop
  starts deletes nothing and lifts the close only if this call added it, before the drop slot is
  released; a close an earlier drop added is never lifted. Until a drop runs the close set is empty
  and a write takes no lock.
- **Stated limits:** in-memory copies of dropped maps (record stores, Merkle trees, search and
  vector indexes) stay until restart. The data stays in old WAL segments and in backups until they
  are collected or expire. A frame left un-applied at boot, or a write the store keeps refusing in
  any map, holds every drop to its deadline (the snapshot is the whole WAL, not only owned frames).
  Index descriptor files are not touched here: `DELETE /api/admin/tenants/{tenant}`
  (`network/handlers/admin.rs`, `delete_tenant`) removes the scalar and vector descriptors of every
  owned map after this drop returns `Done`, except the maps in its `failed`
  (`ac12_delete_drops_the_owned_maps_and_a_rerun_finishes`,
  `ac12_a_drop_error_is_503_keeps_the_policy_and_the_descriptors`,
  `a_map_left_by_the_drop_keeps_its_descriptors`; over the wire `tenant-delete.test.ts`).
- **Maintaining code:** `storage/datastores/write_behind.rs` — `TenantCloses` (`enter`, `close`,
  `lift`, `wait_in_flight`, `try_start_drop`), `InFlightWrite`, `OwnClose`, `DropRunning`,
  `drop_tenant`, `wal_frontier_snapshot`, `owned_writes_durable` and the `enter` call in each write
  entry; `storage/datastores/engine_store.rs` — `drop_tenant`, `owned_map_names`, `drop_map` (with the
  map's record version ranges in `0x12`, one per WAL partition, and its removed keys in `0x13`, one
  range per partition, in the batch of its records);
  `storage/map_data_store.rs` — `check_tenant`, `DropOutcome`, `MapDataStore::drop_tenant`.
- **Enforcing test:** `ac10a_a_drop_waits_for_a_write_parked_in_its_wal_append`,
  `ac10a_a_drop_waits_for_a_write_parked_before_its_queue_insert`,
  `ac10b_a_write_after_the_close_is_refused_and_nothing_reappears`,
  `ac10c_a_drop_waits_while_a_refused_write_holds_the_watermark`,
  `ac10c_on_the_deadline_nothing_is_deleted_and_the_map_stays_writable`,
  `ac10d_no_entry_of_a_pre_drop_or_slot_reappears`,
  `ac10e_a_drop_waits_for_a_backup_write_parked_before_its_inner_call`,
  `ac10f_a_write_refused_by_the_close_leaves_no_retry_and_no_refusal_age`,
  `ac10g_a_frame_left_unapplied_at_boot_holds_the_drop`,
  `ac10h_an_invalid_tenant_is_refused_before_anything_is_closed`,
  `ac10h_a_second_drop_while_one_runs_is_busy`,
  `ac10h_a_failed_broken_or_stopping_store_refuses_the_drop`,
  `ac10h_a_failed_rerun_keeps_the_close_of_an_earlier_drop`,
  `ac10h_a_cancelled_drop_lifts_its_close_and_frees_the_slot`,
  `ac10h_a_cancelled_write_leaves_no_in_flight_count`,
  `a_write_that_begins_after_the_switch_does_not_hold_the_drop`,
  `continuous_writes_of_another_map_do_not_hold_the_drop`,
  `a_registration_raced_by_a_switch_is_taken_back_once` and
  `the_close_is_lifted_before_the_drop_slot_is_freed` (`write_behind.rs`, module
  `tenant_drop_tests`); the store-level drop under `TG-ENG-005`; the version rows,
  `engine_store_tests.rs::record_versions::{mem,rocksdb}::v10_a_tenant_drop_removes_the_version_rows_of_its_maps`;
  the removed keys,
  `engine_store_tests.rs::removed_keys::{mem,rocksdb}::r10_a_tenant_drop_removes_the_removed_keys_of_its_maps`.
- **Violation consequence:** a dropped tenant's map comes back — from a write that raced the drop,
  a buffered entry flushed after it, or a WAL frame replayed at the next start — or a drop that
  failed leaves a tenant refusing writes with nothing deleted, or lifts the permanent close of an
  earlier drop.
- **Discovered by:** SPEC-398 (TODO-859), part SPEC-398b1.
- **Status:** decided, **enforced**.

### TG-KEY-001: Every write of a record holds that record's per-key writer

- **Scope:** every production call of `RecordStore::put`, `update_in_place` and `remove`: the
  client write paths (LWW PUT and REMOVE, `OR_ADD`, `OR_REMOVE`), the tombstone prune pass,
  `ORMapPushDiff` and the embedding write-back.
- **Statement:** every such call runs while its task holds the per-key writer of exactly that
  `(map, key)`, taken from the one `KeyWriterRegistry` of the process. The writer of a key is the
  mutex of the key's stripe in a table of fixed size (`KEY_WRITER_STRIPES`); one key always maps
  to one stripe, two keys may share one, and a task holds at most one writer at a time. For a
  client operation, the writer is taken before the server stamp is minted and before the fan-out
  admission check and lane ticket (`TG-FAN-001`). It is released after these have happened: the
  write-through has returned, the journal entry is recorded, and the operation's fan-out entry is
  enqueued on its key's fan-out lane when `TG-FAN-001` enqueues it. `SERVER_EVENT` and live-query
  delivery run on the lane after the writer is released, in the key's enqueue order.
  `ORMapPushDiff` still sends its `SERVER_EVENT` under the writer, and the order between that event
  and a lane-delivered `SERVER_EVENT` of the same key is not claimed (OR events commute on the
  client). For stamps minted under the writer, stamp order = engine order = durable-queue order
  for one key.
  That equality does not hold across an embedding write-back, and nothing here says what a
  restart recovers on a map with automatic embeddings — see "Not claimed".
- **How it is enforced:** in two parts. That every production call PASSES a writer token of
  its key is enforced by the type and by the store (`TG-KEY-002`): a call of a `RecordStore`
  mutator without a token does not compile, and a token acquired for another key is refused.
  That the token is taken EARLY ENOUGH — before the fan-out admission and lane ticket, before the
  server stamp is minted and before the first read the write depends on — and held until the
  operation's fan-out entry is enqueued still rests on the tests below and on the position
  predicates: the number of acquire sites, the position of the admission and ticket relative to
  the stamp and the first store call, and the position of the enqueue relative to the store call
  and `drop(key_guard)`, re-run when a writer is added. "One registry" is a
  wiring predicate on the server binary — the registry is constructed once and handed to every
  writer — not a property of a type: a service constructed without the shared registry gets a
  private one.
- **Not claimed:**
  - **A timestamp comparison.** An operation whose stamp is not minted under the writer (a
    stamp the caller supplies and the server applies as given) is ordered by arrival: a lower
    stamp that arrives later still replaces a higher one.
  - **That stamp equality identifies a version for stamps the server did not mint.** The
    embedding write-back attaches a vector only if the record still carries the stamp its text
    was read under. Equal stamps mean "the same version" only for server-minted stamps; two
    writes that carry the same caller-supplied stamp are not told apart.
  - **The embedding write-back's stamp.** It is wall-clock time under a synthetic node id, not
    from the server clock. For a key of an embedding-enabled map "stamp order = engine order"
    therefore does not hold across a write-back.
  - **The restart property on embedding-enabled maps.** After an unclean stop, replay can drop
    an acknowledged client write that followed an embedding write-back, because its stamp can be
    lower than the write-back's. Known by reading, not shown by a test. Tracker TODO-778.
  - **The writers that call `MapDataStore` directly** (frontier cursors, device credentials,
    policies). They do not go through the record store and this row says nothing about them.
  - **How long a writer waits.** `acquire` has no bound of its own; what a holder that never
    returns costs is stated in the module doc of `key_writer.rs`.
- **Maintaining code:** `storage/key_writer.rs` (`KeyWriterRegistry`, `acquire`), re-exported at the old path;
  `service/domain/crdt.rs` — `apply_op_under_writer`, the one caller of `apply_single_op`, and the
  prune pass; `service/domain/fanout_lane.rs` — the lane a client write's fan-out is enqueued on
  under the writer and delivered from after it; `service/domain/sync.rs` — `handle_ormap_push_diff`;
  `service/domain/embedding/hook.rs` — `write_back_one_embedding`; `bin/topgun_server.rs`
  constructs the one registry and passes it to each of them.
- **Enforcing test:** `crdt.rs::two_routes_writing_one_key_leave_engine_and_store_on_the_later_stamp`
  — two writes of one key arriving by two routes, the first parked inside the store: memory and
  the durable store both end on the later stamp. Runs in CI (`cargo test`). The table below lists the others and what each one covers.
- **Violation consequence:** two writers of one record that are not serialised can each pass
  the store's own checks and interleave. Memory then serves one value while the durable store
  holds the other, and after a restart the server returns the OLDER of the two although it
  acknowledged and served the newer one; with a refused flush in between, write-behind accounting
  resolves the newer write's log frame although its value was never stored (`TG-WB-005`). An
  embedding write-back that is not serialised with client writes overwrites a client write that
  landed between its read and its put, or attaches a vector computed from the old text to the
  new value. Holding the writer removes these interleavings; it does not make a restart recover
  the last acknowledged write on a map with automatic embeddings (see "Not claimed").
- **Discovered by:** the SPEC-383 implementation review (two concurrent writers of one key under
  a refused flush) and the SPEC-384 call-site sweep (the LWW PUT path and the embedding
  write-back took no writer); fixed and catalogued by SPEC-384a1.
- **Status:** decided, **enforced** — that a call passes its key's token, by the type and the
  store (`TG-KEY-002`); that the token is taken early enough and held long enough, by the tests
  below and by position predicates.

| Enforcer | What it covers | Where it runs |
|----------|----------------|---------------|
| `two_routes_writing_one_key_leave_engine_and_store_on_the_later_stamp` | two routes, the first parked inside the record store: memory and the durable store agree on the later stamp | CI (`cargo test`) |
| `two_routes_writing_one_key_leave_store_staging_and_restart_on_the_later_stamp` | the same with the first writer parked inside the write-behind store: the store, staging and a restart all give the later stamp | CI (`cargo test`) |
| `a_put_that_takes_the_writer_last_carries_the_higher_stamp` | the stamp is minted under the writer: a put parked in front of its acquire while another put of the key completes takes the higher stamp, is recorded second, and its value is the one memory and the durable store keep | CI (`cargo test`) |
| `a_lower_stamped_put_never_lands_after_a_higher_stamped_one` | the mint is not in front of the read of the previous value; the journal order of two puts of one key is their stamp order. It does not need the writer: it passes without one | CI (`cargo test`) |
| `two_routes_and_a_refused_flush_recover_the_later_stamp_after_a_crash` | two routes plus a refused flush: after a crash and recovery the recovered value is the later-stamped one and equals what the live server served | CI (`cargo test`) |
| `an_older_value_arriving_behind_a_refused_newer_one_does_not_win_after_a_crash` | a write parked in the read of the previous value while another sits in a refused flush: it mints after that read, so the later arrival is also the higher stamp, and the value recovered after a crash is the one the live server served. It does not need the writer: it passes without one | CI (`cargo test`) |
| `an_lww_put_waits_for_a_parked_or_push_of_the_same_key` | one registry for LWW and OR writers: an LWW put waits for an `ORMapPushDiff` of the same key | CI (`cargo test`) |
| `a_client_write_during_an_embedding_write_back_is_not_overwritten` | the write-back's read-modify-write holds the writer: a client write during it is not overwritten | CI (`cargo test`) |
| `a_client_write_during_a_write_back_is_still_embedded_and_reaches_the_store` | a client write that waited behind a write-back still enqueues its own embedding event and reaches the store | CI (`cargo test`) |
| `a_stale_embedding_is_never_attached_to_a_newer_value` | the stamp check under the writer: a vector computed from an older text is not attached to a newer value | CI (`cargo test`) |
| `concurrent_same_key_puts_wait_on_the_shared_writer_and_converge_across_a_partition`, `same_key_puts_on_one_node_converge_to_a_higher_stamp_from_across_the_partition` | on a simulated node: two puts of one key wait on the shared writer; the nodes differ while partitioned and converge after it heals, whichever node holds the highest stamp | `pnpm test:sim` (feature `simulation`) |
| `two_different_keys_on_one_stripe_both_complete` | two keys on one stripe exclude each other, the waiter is served on release, and alternating writers all complete | CI (`cargo test`) |
| `registry_holds_no_per_key_state_after_100_000_distinct_keys` | nothing is kept per key written: no stripe is still referenced or locked after 100 000 distinct keys | CI (`cargo test`) |
| `stripe_table_footprint_is_within_the_stated_constant` | the table's size, from the sizes of its parts, is within `KEY_WRITER_FOOTPRINT_BOUND_BYTES` | CI (`cargo test`) |
| `a_second_acquire_by_the_holding_task_on_the_same_stripe_stays_pending` | WHY a task holds at most one writer: a second acquire on the holder's own stripe never returns | CI (`cargo test`) |
| `acquires_of_free_keys_complete_in_one_poll_of_their_task` | taking a free key does not make the task yield: a task that awaits nothing but 1 024 acquires of keys nobody holds is polled once. It guards the write path against paying a trip through the run queue for a lock nobody contends, which is what filled the partition workers' inboxes under CPU pressure. Red when the acquire is charged to the task's cooperative budget: 8 polls instead of 1. Not covered: an acquire of a HELD key, which still waits for the release | CI (`cargo test`) |
| `count_alloc_acquire_is_bounded_on_first_use_and_zero_on_repeat` | a stripe's first use allocates at most once and within the bound; a second pass over the same keys allocates nothing. Measured on macOS arm64 only | local only (`--features count-alloc`, `--ignored`); CI never enables the feature |

### TG-KEY-002: A `RecordStore` mutator cannot be called without a writer token, and refuses a token of another key

- **Scope:** the five methods of the `RecordStore` trait that write a record value — `put`,
  `update_in_place`, `remove`, `put_backup`, `remove_backup` — on every implementor, and every
  call of them in the crate, production and test.
- **Statement:** each of the five takes `&KeyWriteToken`, so a call without a token does not
  compile. The token is the lock guard of its key's writer: it is the only handle on that lock,
  it cannot be copied, and it exists exactly as long as the writer is held (`TG-KEY-001`), so
  presenting one means holding the writer — not having held it once. `DefaultRecordStore`
  checks the token against the `(map, key)` of the call as the first statement of each of the
  five, and the trait's default `update_in_place` does the same before it reads or runs the
  caller's closure. A token acquired for another key, for another map, or for another key that
  shares the requested key's stripe — whose lock it does hold — is refused before anything is
  written, notified or mutated. The check is always on; it is not a debug assertion and is
  behind no feature.
- **What a refused call looks like:** the store logs it once, at error level, with the pair the
  token was acquired for, the pair it was presented for and the mutator's name: a mismatch is a
  defect of the server's own caller, never load and never client input. The error keeps the
  typed mismatch as its source at the store boundary and prints one fixed sentence that names no
  map and no key; that sentence is all a client can be sent. The client sees an internal,
  retryable error: the refused write is valid and succeeds once the server is fixed. Until then
  that client re-sends and is refused every time, and the store's error line is the signal.
- **Not claimed:**
  - **"No write without a token."** The claim is "no `RecordStore` mutator without a token".
    `MapDataStore` takes no token, and the writers that call it directly are listed under
    `TG-KEY-001`.
  - **The methods that change resident or engine state, or flush, without writing a new record
    value** (`evict`, `evict_all`, `evict_expired`, `evict_lru`, `clear`, `reset`, `destroy`,
    `init`, `get`, `get_all`, `soft_flush`) take no token.
  - **The methods that hand out the raw engine or data store** (`storage`, `map_data_store`)
    stay on the trait and take none. They have no production caller; nothing but a grep keeps it
    so.
  - **That a method is on the right list.** The classification test below fails on a method
    nobody classified; a method put on the wrong list passes it.
  - **That the token was taken early enough or is held long enough.** The borrow covers the
    store call, not the caller's critical region; that part is `TG-KEY-001`'s.
  - **A way for a client to retire a write the server refuses on every attempt.** Its queue
    head stays blocked until a fixed server is deployed.
- **Maintaining code:** `storage/record_store.rs` — the trait's five signatures, the default
  `update_in_place`, `KEY_WRITER_MISMATCH_CONTEXT`; `storage/impls/default_record_store.rs` —
  `refuse_foreign_token` and its five calls; `storage/key_writer.rs` — `KeyWriteToken`, `check`,
  `KeyWriterMismatch`.
- **Enforcing test:** `default_record_store.rs::a_token_for_another_key_is_refused_and_nothing_is_written`
  — for each of the five mutators, over a token of another key, of another map and of another
  key on the same stripe: a typed mismatch, both keys' values unchanged, no data-store call, no
  observer notification, no closure run, one error line, and a text that names no key. Runs in
  CI (`cargo test`). The table below lists the others and where each one runs.
- **Violation consequence:** a caller that locked the wrong key, or no key, writes a record
  outside its writer. That is the interleaving `TG-KEY-001` exists to remove: memory serves one
  value while the durable store holds the other, and a restart returns the older one. Without
  the signatures a new caller that forgets the writer compiles and passes every test that does
  not race it.
- **Discovered by:** the SPEC-384 call-site sweep, which found the rule held only by counting
  acquire sites; SPEC-384b1 introduced the token type and SPEC-384b2 the signatures and the
  refusal.
- **Status:** decided, **enforced** — for the five existing mutators by their signatures, which
  CI compiles at every call site, and by the store's check; a method added to the trait is
  caught by the classification test, which checks that it was classified and not that it was
  classified correctly.

| Enforcer | What it covers | Where it runs |
|----------|----------------|---------------|
| the five signatures | every call site of the five mutators is compiled with a token | CI: every build and `cargo test --all-targets` |
| `a_token_for_another_key_is_refused_and_nothing_is_written` | each of the five mutators of `DefaultRecordStore` refuses a token of another key, of another map and of another key on the same stripe; nothing is written; one error line; the text a client would get names no key | CI (`cargo test`) |
| `the_default_update_in_place_refuses_a_foreign_token_before_the_closure_runs` | the trait's default `update_in_place` refuses before the caller's closure runs, and does not log | CI (`cargo test`) |
| six one-statement mutants, one per mutator and one for the default body | removing one refusal turns exactly that mutator's observation red | one shot, at landing; not a guard |
| `every_method_of_the_record_store_trait_is_classified` | every method of the trait, `fn` and `async fn` (32), is on exactly one of four lists — takes the token; reads only; changes resident or engine state, or flushes, without writing a new record value; hands out the raw engine or data store — so a new method fails the test until it is classified. **It checks classification, not behaviour — a wrong label passes; it reads source text** | CI (`cargo test`) |
| a production call with its token argument deleted | does not compile | one shot, at landing; not a guard |
| the doctest pair on `RecordStore::put` | the same, as a `compile_fail` block with a `no_run` twin that differs only in the token | LOCAL only (`cargo test --doc`); no CI job runs doc tests; not a guard |
| `a_token_covers_exactly_the_key_it_was_acquired_for` | a token answers for its own pair only, not for another key of its own stripe; while it lives the key's writer is taken | CI (`cargo test`) |
| `check_names_both_identities_on_a_mismatch_and_is_ok_on_a_match` | `check` names both pairs and the error survives `anyhow` | CI (`cargo test`) |
| `assert_not_impl_any!(KeyWriteToken<'static>: Clone, Copy)` | the token cannot be copied | CI: the test build fails to compile |

### TG-DISP-001: A message is handled by the same code top-level and inside a `BATCH` envelope

- **Scope:** every client message the WebSocket handler dispatches to a domain service
  (`network/handlers/websocket.rs`), whether it arrives as its own frame or as an inner item of a
  `BATCH` envelope, and the classification of a message into an operation (`service/classify.rs`).
- **Statement:**
  (a) *One entry.* A message that is not itself an envelope is routed and answered by one
  function, `dispatch_one_message`, on both paths. The envelope only unpacks: it walks its inner
  items in order and hands each to that function, awaiting one before the next. So whatever a
  message is answered with top-level — an acknowledgement, a per-op refusal, a 429 back-off
  frame — it is answered with inside an envelope, and the answers of one envelope leave in
  envelope order.
  (b) *The split.* An `OP_BATCH` is always split by its keys' partitions and each sub-batch runs
  on that partition's worker, top-level or enveloped. Classification refuses a whole `OP_BATCH`
  (`ClassifyError::RequiresPartitionSplit`), so no transport can hand one to the global worker by
  classifying it.
  **Exceptions — four, and each is a difference between the two paths:**
  1. `DeviceHello` is handled in the connection's read loop. Inside an envelope it is not accepted.
  2. `ClientApplyAck` is handled in the read loop as well. Inside an envelope it is not accepted.
  3. A nested `BATCH` is not unpacked: an envelope is one level deep.
  4. The rate-limit charge is taken in the read loop, per frame, after the envelope is unpacked
     there: what an envelope costs is `TG-RATE-001`.
- **Not claimed:**
  - **An answer to what the envelope does not accept.** A `DeviceHello`, a `ClientApplyAck` or a
    nested `BATCH` inside an envelope is dropped with a log line and the client gets no frame.
    The same holds for an inner item that does not decode, except a `QUERY_SUB` answered by
    `TG-LIVE-006` (d) and a search answered by `TG-SRCH-001`, and for a truncated tail: the rest of
    a truncated envelope is not dispatched and nothing says so. Tracker TODO-785.
  - **That nothing can build a batch without a partition.** An operation can still be constructed
    by hand with no partition and passed to a service directly; simulation and unit tests do. The
    dispatcher does not refuse it. What keeps such a batch correct is the per-key writer
    (`TG-KEY-001`), not its route.
  - **That a full worker inbox is what the back-off test produces.** The first enforcing test
    stages the overload error at the service; that a full inbox raises that error is the
    dispatcher's own test.
  - **Any transport other than the WebSocket envelope.** HTTP sync builds its sub-batches per
    partition itself and has no envelope.
- **Maintaining code:** `network/handlers/websocket.rs` — `dispatch_one_message`, its two callers
  `dispatch_message` and `dispatch_envelope`, `UnpackedEnvelope::unpack`, which decodes an
  envelope's inner items in the read loop, and `dispatch_op_batch`;
  `service/classify.rs` — the `OpBatch` arm of `classify`; `service/operation.rs` —
  `ClassifyError::RequiresPartitionSplit`. Citations are line-number-free, per `TG-OR-004`.
- **Enforcing test:** one per property, each shown red on a tree with that property removed.
  Clause (a) is not one property but four, and no single test holds "the same code on both paths":
  - *the back-off answer* — `an_overloaded_inner_message_is_answered_with_a_back_off_frame`;
  - *the principal an inner message is authorized as* —
    `an_enveloped_message_is_authorized_as_the_connections_principal`;
  - *the connection an inner message is handled for* —
    `an_enveloped_single_write_is_handled_as_its_connections_write`;
  - *envelope order* — `tests/integration-rust/enveloped-op-batch.test.ts`, and only it: no Rust
    test sees the order. A tree that dispatches the inner items last-to-first, or all at once, is
    green on every in-process test and red on this one.
  Clause (b), *the split* — `an_enveloped_op_batch_is_split_onto_its_keys_partition_workers`.
  The four Rust tests are in `websocket.rs`'s test module and run in CI (`cargo test`); the
  integration test runs in CI (`pnpm test:integration-rust`). The table below says what each was
  shown red on, and lists the others. What the tests do not hold: any other argument or branch the
  two paths could come to differ in. That there is one entry at all is held by structure — one
  `.classify(` call site in `websocket.rs` — and not by a test.
- **Violation consequence:** an enveloped `OP_BATCH` that is classified whole runs on the global
  worker with no partition: every op of it is serialised behind one worker, one refused op fails
  the whole batch at validation, and the client is sent nothing — no per-op refusal, no
  acknowledgement of the accepted ops, no back-off frame when the server is overloaded. A client
  waiting for a verdict on those ops receives none.
- **Discovered by:** the SPEC-384 call-site sweep (the envelope kept its own classify-and-dispatch
  block, the one production caller that classified an `OP_BATCH` whole); fixed and catalogued by
  SPEC-384a2.
- **Status:** decided, **enforced** — by the tests below; not by a type.

| Enforcer | What it covers | Where it runs |
|----------|----------------|---------------|
| `an_overloaded_inner_message_is_answered_with_a_back_off_frame` | clause (a), the back-off answer: an overloaded `CLIENT_OP` is answered with one 429 frame top-level and inside an envelope, and so is an overloaded enveloped `OP_BATCH`. Shown red on the tree where the envelope splits an `OP_BATCH` but keeps its own block, without the 429 arm, for every other message: the enveloped `CLIENT_OP` got no frame. It does not see the principal or the connection id: the overload is staged before either is read | CI (`cargo test`) |
| `an_enveloped_message_is_authorized_as_the_connections_principal` | clause (a), the principal: under a policy that admits a write only for the principal its record names, one `OP_BATCH` is answered differently for two principals, and for each of them the enveloped frames are byte-equal to the top-level ones and the same records are stored. Shown red, 20 of 20, on the tree where the envelope hands its inner messages on with no principal: every op was refused | CI (`cargo test`) |
| `an_enveloped_single_write_is_handled_as_its_connections_write` | clause (a), the connection id: a `CLIENT_OP` that names no connection is taken by the CRDT service for a trusted internal call — the caller's stamp is kept and the schema check is skipped. Top-level and enveloped alike, a valid write is stored under a stamp the server minted, and a write the map's schema rejects gets no frame and is not stored. Shown red, 20 of 20, on the tree where the envelope keeps its own block — with the 429 arm — that does not set the connection id: the client's stamp was stored and the schema-invalid write was acknowledged and stored | CI (`cargo test`) |
| `an_enveloped_op_batch_is_split_onto_its_keys_partition_workers` | clause (b): the ops of one enveloped `OP_BATCH` whose keys fall in two partitions reach the service labelled with those two partitions. Shown red on the tree before the fix: one batch with no partition. What it reads is the label the dispatcher routes by; that a label reaches its worker is the dispatcher's own test | CI (`cargo test`) |
| `an_enveloped_op_batch_refusal_is_answered_like_a_top_level_one` | the frames answering a batch with one refused op are byte-equal on both paths; the accepted op is stored and the refused one is not | CI (`cargo test`) |
| `nested_empty_op_batch_emits_no_frame` | an empty enveloped `OP_BATCH` is not dispatched and gets no frame, while a non-empty one after it in the same envelope is dispatched and acknowledged. Shown red on the tree where the envelope skips an inner `OP_BATCH` | CI (`cargo test`) |
| `classify_refuses_an_op_batch` | classification returns `RequiresPartitionSplit` for an `OP_BATCH` | CI (`cargo test`) |
| `tests/integration-rust/enveloped-op-batch.test.ts` | clause (a), envelope order — the only enforcer of it — against a real server binary: an enveloped `OP_BATCH` with one refused op is answered with the refusal and the acknowledgement of the accepted ops, ahead of the acknowledgement of a write placed after it in the same envelope. Shown red on the tree that dispatches the inner items last-to-first and on the tree that dispatches them all at once: nothing arrived ahead of the later write's acknowledgement | CI (`pnpm test:integration-rust`) |

### TG-DISP-002: A panic in an operation's handler costs exactly that operation

- **Scope:** what `PartitionDispatcher`'s workers run (`service/dispatch.rs`): every operation
  dispatched to a partition worker or to the global worker; and the tail of a `QUERY_SUB`, which
  runs in a subscribe task off the worker: `spawn_subscribe_task`'s outer task contains its tail's
  panic in the same way, counted in the same series (`TG-LIVE-006`).
- **Statement:** a panic while a worker serves an operation — in the pipeline's `poll_ready`, in the
  synchronous part of `call`, in a poll of the future it returns, or in the `Drop` of the panic
  payload — ends that operation and nothing else. Its caller is answered
  `OperationError::Internal` with a fixed text that holds nothing of the payload, transient because
  the operation may be half applied. It is counted once in `topgun_operation_panics_total`
  (registered at zero) and logged once at `ERROR` with the worker, the service, the call id, the
  partition and the cut, escaped panic message; the operation itself is never formatted, but that
  message may hold a value of it. Its load-shed permit is released. The worker serves the next request, one already queued included.
- **Not claimed:**
  - **A frame for a single-message request that failed** (tracker TODO-1089), except a `QUERY_SUB`
    and a search, which are answered (`TG-LIVE-006`, `TG-SRCH-001`), or progress of a frame that holds an operation panicking
    every time (tracker TODO-1090).
  - **That an LWW op is applied once**, or the fan-out a panic skipped. An OR add sent again
    after a panic that came behind its mutation changes nothing (TG-OR-009), and nothing tells a
    subscriber of the entry the panic did not announce; an OR-Map sync client receives it with its
    next Merkle walk, a live-query subscriber with no walk is not shown to receive it. An LWW op
    sent again is applied again (trackers TODO-1069, TODO-1090).
  - **The state a panic leaves half written:** a write in memory and not in the store (TODO-992), a
    subscriber that was not told, and, until a restart, a pinned WAL watermark of the partition or a
    pending entry sequence that holds tombstone pruning on the whole node (TODO-672); also a staging
    slot with no entry until the key's next write, and a tombstone the prune index does not know.
  - **State a handler changed under a lock that does not poison** before it panicked.
  - **Containment of** a panic while unwinding, a stack overflow, an allocation failure, or a panic
    outside a worker's operation: the WebSocket read loop (TODO-1091), background tasks (TODO-804).
  - **A bound on log volume** under a client that triggers a panic at will, beyond the op budget
    (`TG-RATE-002`).
  - **Panicked operations in `topgun_operations_total`**, `topgun_operation_errors_total` and
    `/api/status`.
- **Maintaining code:** `service/dispatch.rs` — `spawn_worker`, and the registration of the counter
  in `PartitionDispatcher::new`; `service/domain/query.rs` — `spawn_subscribe_task`. Citations are
  line-number-free, per `TG-OR-004`.
- **Enforcing test:** `a_handler_panic_costs_its_operation_only`,
  `a_handler_panic_returns_its_load_shed_permit`, `a_handler_panic_is_answered_without_its_message`,
  `a_handler_panic_is_logged_once_with_its_worker_and_service` and
  `a_handler_panic_is_counted_from_zero`, in `dispatch.rs`'s test module, and
  `tests/handler_panic_integration.rs`, what a WebSocket client sees. All run in CI (`cargo test`).
  Each was shown red on the trees the table names. That no profile aborts on a panic is
  `no_cargo_profile_sets_panic_abort`'s.
- **Violation consequence:** one panic ends a worker task until a restart. A partition worker takes
  the writes of its partitions with it; the global worker takes every query, sync and search and the
  heartbeat answer, so every client of the node reconnects in a loop.
- **Discovered by:** the dispatch row of TODO-804; fixed and catalogued by SPEC-438.
- **Status:** decided, **enforced**.

| Enforcer | What it covers | Where it runs |
|----------|----------------|---------------|
| `a_handler_panic_costs_its_operation_only` | the four shapes on both kinds of worker: the panicking operation is `Internal`, the one queued behind it and a later one are answered. Shown red with no catch, with the catch around the returned future only, and with the payload dropped outside a catch | CI (`cargo test`) |
| `a_handler_panic_returns_its_load_shed_permit` | a node with room for one operation still serves. Shown red on a load-shed layer that gives its permit back after the await instead of by drop | CI (`cargo test`) |
| `a_handler_panic_is_answered_without_its_message` | the fixed text, the disposition and the code. Shown red with the panic's message in the error | CI (`cargo test`) |
| `a_handler_panic_is_logged_once_with_its_worker_and_service` | one `ERROR` line per panic, its fields, the cut on a character boundary. Shown red with `Display` formatting, with no cut, at `WARN`, and with a byte cut | CI (`cargo test`) |
| `a_handler_panic_is_counted_from_zero` | the counter. Shown red with no registration and with no increment | CI (`cargo test`) |
| `a_panicking_batch_is_answered_500_and_the_next_one_is_acked`, `the_global_worker_answers_after_a_panicking_subscribe` | the wire: one `ERROR` 500 and no `OP_ACK`, later batches acknowledged; a later `QUERY_SUB` and a `PING` answered. Both shown red with no catch | CI (`cargo test`) |

### TG-FAN-001: One key's fan-out is delivered in apply order off the writer, and a write is refused before it changes anything when its lane cannot take it

- **Scope:** the fan-out of `CrdtService`'s three fan-out sites on one node: two for applied writes —
  `apply_op_under_writer` (every client op) and `handle_expire_record` (the expiry removals): the
  `SERVER_EVENT` broadcast and the live-query delivery (`QueryRegistry::deliver_mutation`) of each —
  and `cover_replay`, the own-only entry of a replayed op, which belongs to no applied write, carries
  the key's stored record and is delivered to the replaying connection's live queries alone, with no
  `SERVER_EVENT` (`QueryRegistry::deliver_own_confirm`, `TG-LIVE-008` (c)); and
  `QueryRegistry::fence_lanes`. The journal entry stays under the writer and is not in scope.
- **Statement:** for one `(map, key)`, fan-out entries are consumed in the order their writes were
  applied, a replay's own-only entry after every write of the key applied before the replay's check
  and before every later one. An applied write is enqueued for fan-out, under its key's writer, when
  after its apply its key has a pending lane entry (one enqueued whose delivery has not returned) or
  its map has a receiver: a query subscription or a follower (`TG-SYNC-006`); the pending entry is
  read first. A replay's own-only entry, which serves live queries alone, is enqueued when its key has
  a pending entry or its map holds a query subscription. No such write is left without fan-out, except by a lane-consumer
  panic, which disconnects the map's receivers (`fanout_failed`). A write, or a replay due a
  cover stamp, is refused with the transient `429 Overloaded` before it changes anything when its
  key has at least 1024 pending entries, or when, at its admission, its key has a pending entry or
  its map has a receiver and its lane is at its entries or bytes bound (16 384 entries,
  64 MiB). Every client write and expiry removal takes a lane ticket under its key's writer before
  its stamp and its apply, and such a replay before its cover stamp, and gives it back when its
  entry is consumed or when it is not enqueued. `fence_lanes` resolves once every ticket taken
  before its call has been given back, and does not wait for tickets taken after it. The expiry
  removals of one key are admitted or refused together.
- **How it is enforced:** there are `clamp(available_parallelism, 1, 16)` lanes; the lane of a key
  is its key-writer stripe (`storage/key_writer.rs::stripe_of`) modulo the lane count, so one key
  always lands on one lane, and each lane is a FIFO with one consumer thread (`topgun-fanout-{i}`).
  A lane's pending counts, entries, charge and outstanding tickets live under one lane lock: the
  enqueue reads the key's pending count under it before it reads the subscription registry, and the
  consumer lowers the count under it after the delivery's last read of the registry. A delivery
  takes its map's candidates (`TG-LIVE-005`) as shared handles and holds no guard after; a
  `SERVER_EVENT`'s targets are the map's receivers, each connection once, kept as one shared set
  that a change clears only when a connection becomes a receiver of the map or ceases to be one. Both
  carry every subscription whose `register`, and the set every follower whose `follow`, returned before
  the read, and none whose removal did. Admission reads two atomics, the map's counts of subscriptions
  and of followers, and takes no lock of the map's index. A map's entry goes with its last query and
  last follower. The registry lists, per connection, the maps it queries or follows; an unsubscribe and
  a disconnect go by that list and visit no other map. **Lock
  order**, of the lanes, the registry (`QueryRegistry`: the outer guard of its maps), a map's index
  (`s`, its structure; `conns`, its connection set; `tracking`, the shards of its reverse index),
  the windows and the snapshot buffers: `lane < buffer < outer guard < s < conns`, and `outer guard
  < window < tracking shard`. The `s`/`conns` branch and the `window`/`tracking` branch are never
  held together. A connection's list of maps is a leaf under `outer guard`: it is changed under the
  outer guard of the map it gains or loses, and copied out before a removal visits its maps. The
  registry's reservation lock (`TG-LIVE-006`) comes first: `reservation <
  buffer < outer guard < s < conns`; it is taken only by `reserve`, `register_reserved`,
  `unregister`, `unregister_by_connection` and a reservation guard's drop, none of them under
  another lock of this list or a lane or stage lock, and the public `register` does not take it.
  Under a lane lock only an outer read guard and the loads of the two counts are taken; a
  delivery holds no lane lock. Under a buffer lock the close takes the fold's window and shard locks
  and, after them, outer and `s`. `register`, `follow` and the removals hold the outer guard across the
  change of `s`; every other reader or change of an index clones its handle and releases the outer guard
  first. `s` is never read-locked twice on one thread; a fill of the connection set holds `s` for
  reading from the read of the counts until the set is stored. The subscriptions a removal takes
  out, the connection set it clears and the index of a map it empties are dropped, and the windows
  are detached from the reverse index, with no outer or `s` guard held; no subscription is upgraded
  or freed under a window lock. A filter's placement is chosen before `register` takes the outer
  guard, under `s` for reading once per conjunct. The fence's cut on a lane is the sequence the next
  ticket would get; it passes once no outstanding ticket is below it. The consumers hold the
  registry only by `Weak`, are signalled when it is dropped and are never joined; they are spawned
  once, at the first enqueue and outside the lane lock, and a consumer that cannot be spawned stops
  the process (logged at `ERROR`, then `abort`) instead of being spawned again, since a second spawn
  would give a lane two consumers. Each delivery runs under `catch_unwind`. The position predicates
  of `TG-KEY-001` cover where the admission, the ticket and the enqueue sit. A connection's delta
  stage (`TG-LIVE-004`) adds `buffer < stage` and `shed < stage`: the stage lock is a leaf — nothing
  of this list, and no other stage, is taken under it, only the channel's own `try_reserve` and the
  unbounded send of a re-snapshot request — the close takes it under the buffer lock, and a node
  shed runs with no stage lock of the pusher held and takes one victim stage at a time. A live
  delivery adds `window < stage`: it takes its connection's stage lock under its window's lock (the
  push or mark of `TG-LIVE-001`(b)), and nothing takes a window lock under a stage lock; its handle
  lookup is made before the window lock and its node shed after it, so neither the connection
  registry nor the shed is taken under a window lock. The tests below.
- **Not claimed:**
  - A hard entries or bytes bound: both are soft by the writes between their admission and their
    enqueue (at most one per held key writer; `n` entries for an expiry admission of `n`
    removals), and a key reaches at most `1023 + n` pending entries through one expiry admission.
    The node's lanes hold at most `L × 64 MiB` plus those writes' charges.
  - An order across keys: writes of different keys — also from one connection in sequence, and
    of one map — can reach a subscriber in another order than they were applied, since their
    lanes deliver independently. One key's order and the converged state are kept, as across the
    nodes of a cluster — the frames of different keys may still leave in another order; one
    window's staged deltas follow its applies (`TG-LIVE-001`(b)).
  - Entries queued when the process stops: they are discarded (the writes are durable; their
    subscribers reconnect).
  - A per-map share of a lane: one map with receivers whose fan-out is slow can fill lane *i*, and
    then every write on lane *i* to a map with a receiver, or to a key with a pending entry, is
    refused — also on a map whose last receiver has just left.
    `topgun_fanout_lane_refusals_total{lane}` shows which lane refuses.
  - That only matching writes take lane entries: every write of a map that has a receiver is
    enqueued, so non-matching writes can fill a lane (a superset pre-check at admission is
    TODO-1062).
  - A subscribe's latency bounded by its own map's fan-out: `fence_lanes` waits on every lane,
    so it includes the node-wide lane backlog (`topgun_fanout_lane_fence_wait_seconds`). A write
    whose store call never returns (TODO-1039) holds its ticket, and every later live subscribe on
    the node waits on it. While a subscribe waits on the fence its buffer stays open and captures
    every delivered write of its map, so a backed-up lane makes its 4096-key overflow
    (`TG-LIVE-001`(c)) likelier.
  - That a write the store would refuse for good is answered with that refusal first: on a full
    lane the lane admission, which runs before the store's own admissions, answers with the
    transient 429, and the permanent refusal comes once the lane admits the resend.
  - The order between a writer's `OP_ACK` and other subscribers' frames of its write: the ack can
    precede them.
  - That the earlier ops of a refused sub-batch are not applied twice: the client sends the whole
    sub-batch again, and the ops applied before the refused one are applied again with new stamps,
    as for every transient refusal.
- **Maintaining code:** `service/domain/fanout_lane.rs` (`FanoutLanes`, `LaneTicket`, the
  consumer, the fence); `service/domain/query.rs` — `QueryRegistry::admit_fanout`,
  `admit_fanout_many`, `enqueue_fanout`, `enqueue_own_confirm`, `fence_lanes`, `holds_subscription`, `has_receiver`, `subscribers`,
  `register`, `follow`, `remove_from`, `unregister`, `remove_if_same`, `unregister_by_connection`, and the fence in
  `subscribe_tail`; `query/sub_index.rs` (`MapIndex`: the count, the connection set, the
  candidates, the removals);
  `service/domain/crdt.rs` — `apply_op_under_writer`, `cover_replay` and `handle_expire_record`;
  `storage/key_writer.rs` — `stripe_of`.
- **Enforcing test:** `a_keys_frames_arrive_in_apply_order`,
  `a_write_refused_by_the_lane_leaves_store_wal_and_journal_unchanged`,
  `a_key_at_its_bound_is_refused_after_the_last_unsubscribe`,
  `a_server_event_that_cannot_be_encoded_still_runs_the_live_query_delivery`,
  `a_panicking_entry_is_contained_and_the_lane_goes_on`,
  `a_write_parked_between_apply_and_enqueue_holds_the_fence`,
  `expire_admits_every_removal_of_a_key_at_once`,
  `the_fence_resolves_under_hand_over_hand_writers_on_every_lane`,
  `a_newer_write_is_not_folded_under_a_queued_older_one_after_the_last_unsubscribe`,
  `the_lane_bounds_hold_for_a_pending_key_after_the_last_unsubscribe`,
  `the_lane_threads_end_once_the_registry_is_dropped`,
  `every_lane_series_is_registered_at_zero_and_a_fence_is_observed`,
  `a_node_shed_runs_with_no_window_lock_held`; the receivers and the connections' lists, by the tests
  `TG-SYNC-006` names. Each was shown red on the
  mutant the table below names.
- **Violation consequence:** a subscriber receives one key's changes out of order and ends on an
  older value; a write is left without fan-out and its subscribers hold a stale row; a write
  refused after it changed something is applied twice on the client's resend; or a live
  subscribe's snapshot folds a queued older value over the newer one its scan read.
- **Discovered by:** TODO-931 (fan-out ran under the key writer, so its cost blocked the writer
  and its stripe); designed and catalogued by SPEC-433c.
- **Status:** decided, **enforced**.

| Enforcer | What it covers | Where it runs |
|----------|----------------|---------------|
| `a_keys_frames_arrive_in_apply_order` (`crdt.rs`, proptest) | per-key order: concurrent writers on up to eight keys, the lanes parked and released at random points, and one writer stopped right after it released its key's writer while another writes the key; every write is delivered and each key's `SERVER_EVENT`s and `QUERY_UPDATE`s follow apply order. Shown red on the tree that picks the lane round-robin and on the tree that enqueues after `drop(key_guard)` | CI (`cargo test`) |
| `a_write_refused_by_the_lane_leaves_store_wal_and_journal_unchanged` (`crdt.rs`) | a refusal at the entries bound leaves the store value, every file of the WAL directory and the journal byte for byte as before, takes no ticket and is `Overloaded` (wire code 429). Shown red on the tree that admits after `apply_single_op` | CI (`cargo test`) |
| `a_key_at_its_bound_is_refused_after_the_last_unsubscribe` (`crdt.rs`) | the per-key bound: with 1024 entries of `k` pending and the map's last subscription gone, a write of `k` is refused and a write of another key of the lane is admitted. Shown red on the tree that checks the bound only while the map holds a subscription, and on the tree without the bound | CI (`cargo test`) |
| `the_lane_bounds_hold_for_a_pending_key_after_the_last_unsubscribe` (`crdt.rs`) | the entries bound under the enqueue condition: with `k` pending on a full lane and the last subscription gone, a write of `k` is refused (`bound="entries"`) and leaves the store unchanged; a key with nothing pending is admitted. Shown red on the tree that tests the lane bounds only while the map holds a subscription | CI (`cargo test`) |
| `a_server_event_that_cannot_be_encoded_still_runs_the_live_query_delivery` (`query.rs`) | a `SERVER_EVENT` encode failure disconnects its target and the entry's live-query delivery still runs: the subscriber's open buffer captures the write and its snapshot carries it. Shown red on the tree whose consumer returns on the encode error | CI (`cargo test`) |
| `a_panicking_entry_is_contained_and_the_lane_goes_on` (`crdt.rs`) | a delivery panic is counted, gives back the entry's ticket and counts, disconnects the map's query holder, lets the fence resolve, and the lane delivers the next entry. Shown red on the tree without `catch_unwind` | CI (`cargo test`) |
| `expire_admits_every_removal_of_a_key_at_once` (`crdt.rs`) | one entry below the entries bound, all three expired tags of a key are removed; at the bound none is and the expire returns `Overloaded`. Shown red on the tree that admits each removal on its own | CI (`cargo test`) |
| `the_fence_resolves_under_hand_over_hand_writers_on_every_lane` (`fanout_lane.rs`) | a fence resolves while writers on every lane take a fresh ticket every millisecond and give the previous one back only after it, so no lane's outstanding count is ever zero. Shown red on the tree whose fence waits for the count to reach zero | CI (`cargo test`) |
| `the_lane_threads_end_once_the_registry_is_dropped` (`crdt.rs`) | every consumer of a registry ends within 1 s of the registry's drop, counted per registry. Shown red on the tree whose consumers hold the registry by `Arc` | CI (`cargo test`) |
| `a_failed_consumer_spawn_is_never_retried` (`fanout_lane.rs`) | a consumer whose spawn fails stops the start for good (in test builds its panic poisons the start; in production the process aborts): a second start spawns nothing, so no lane gets a second consumer. Shown red on the tree that retries the start | CI (`cargo test`) |
| `every_lane_series_is_registered_at_zero_and_a_fence_is_observed` (`fanout_lane.rs`) | every lane gauge and counter, and the refusal counter for each `bound`, is on the first scrape at zero; one fence gives a histogram count of 1. Shown red on the tree that registers no series at construction | CI (`cargo test`) |
| `a_register_after_the_set_was_cached_is_delivered_to`, `an_unregistered_subscription_is_delivered_nothing_more`, `a_subscription_removed_by_identity_is_delivered_nothing_more`, `a_disconnected_connections_subscriptions_are_delivered_nothing_more`, `a_removed_subscription_is_freed_by_its_remover` (`query.rs`) | the index and the connection set follow every change of the map's subscriptions and keep no removed subscription alive. The first four each shown red on the tree whose mutator leaves its subscription in, or out of, the connection set (`register`, `unregister`, `remove_if_same`, `unregister_by_connection`); the last on the trees whose removal, and whose disconnect, leave the subscription in the `always` list | CI (`cargo test`) |
| `an_unregister_forgets_the_sets_of_exactly_the_maps_it_changed` (`query.rs`) | an unregister clears the connection set of every map it changed and of no other. Shown red on the tree that changes the first map only and on the one that clears every map's set | CI (`cargo test`) |
| `a_map_resubscribed_after_its_last_subscription_left_holds_nothing_stale` (`query.rs`) | the index goes with the map's last subscription. Shown red on the tree whose `unregister` keeps the emptied entry | CI (`cargo test`) |
| `admission_does_not_wait_for_the_index` (`query.rs`) | admission answers, correctly, while the index is being changed. Shown red on the tree that reads the structure and on the one that answers "empty" | CI (`cargo test`) |
| `the_first_write_after_a_register_is_delivered` (`query.rs`) | the count admission reads follows `register`. Shown red on the tree whose `register` leaves the count | CI (`cargo test`) |
| `a_connection_is_a_target_while_it_holds_a_query` (`query.rs`) | the `SERVER_EVENT` targets through a connection's first and last query, by every removal and a replacement. Shown red on the trees whose `unregister` does not lower the count, that keep the set at a connection's last query, and that keep it at its first | CI (`cargo test`) |
| `every_set_read_after_a_register_returned_carries_it` (`query.rs`) | the races between a fill of the connection set and a change. Shown red on the tree whose fill stores the set after it released the structure | CI (`cargo test`) |
| `a_write_parked_between_apply_and_enqueue_holds_the_fence`, `a_newer_write_is_not_folded_under_a_queued_older_one_after_the_last_unsubscribe` (`query.rs`) | the ticket and the pending-key enqueue, as `TG-LIVE-001` lists them | CI (`cargo test`) |
| `a_node_shed_runs_with_no_window_lock_held` (`query.rs`) | the node shed's position in `window < stage`: a live delivery whose staged bytes pass the node budget runs the shed once its window lock is released, and the shed still marks the victim's stream. Shown red on the tree that pushes and sheds (`push_query_updates`) inside the continuation and on the one without the shed call | CI (`cargo test`) |

### TG-LIVE-001: A live query's snapshot carries the writes made during its scan and precedes every update of its subscription

- **Scope:** a live (`snapshot_only = false`) query subscription served by one node: its
  snapshot `QUERY_RESP`, the `QUERY_UPDATE`s of that registration, and the writes whose fan-out
  entry is enqueued on the fan-out lane (`TG-FAN-001`) from `CrdtService`'s two write fan-out
  sites, and a replay's own-only entry (`TG-LIVE-008` (c)).
- **Statement:** for a live subscription served by one node:
  (a) its snapshot `QUERY_RESP` is enqueued on the connection before every `QUERY_UPDATE` of that
  registration;
  (b) for every key, the subscriber ends on the last write of the key whose fan-out ran: the last
  frame of that registration the connection is sent that concerns the key reflects it, and one
  subscription's deltas reach its connection's delta stage in the order of its window's applies: a
  live delivery applies, projects, encodes and pushes in one critical section of the window's
  lock, so no delivery on another lane applies to that window between another delivery's apply and
  its push; so a displacement `LEAVE` or a promotion `ENTER` of a key is never staged before, nor
  after, a delta of that key from an apply on the other side of it, and for every key the last
  frame of the registration that concerns it reflects the key's place in the window after the last
  apply that changed it;
  (c) an overflow (more than 4096 distinct keys of any event kind captured) answers with the
  snapshot and then `QUERY_SNAPSHOT_OVERFLOW`, sent by the subscribe's task, and that registration
  is removed; a full outbound queue is no overflow: a live subscribe waits, with no timeout, for a
  slot on its connection's outbound queue before it waits for its scan permit, and sends its
  snapshot through that slot (`TG-LIVE-006`); a live subscribe that is shed, or that the
  operation timeout ends, before its registration (in its prefix on the global worker, or refused
  admission, `TG-LIVE-006`) is answered with an empty snapshot and then `QUERY_SNAPSHOT_OVERFLOW`,
  so the client resubscribes instead of waiting for a snapshot that will not come (an overflow
  alone would be held by the client until a snapshot came); a registered subscribe is not ended by
  the operation timeout (`TG-LIVE-006`); the
  TypeScript client applies that empty snapshot as an answer (`QueryManager.handleQueryResp`,
  `applyQueryResp`; `QueryHandle.onResult`): the handle is settled with no rows and no error —
  `whenSettled()` resolves, the rows it held leave with change events, except those of the client's unresolved own writes
  (`TG-LIVE-008` (d)), an MCP `subscribe` takes
  `[]` as its baseline — until the resubscribe after the backoff (`handleQueryError`) answers,
  and an overflow after three resubscribes of one chain raises the overflow error and leaves the
  handle empty until the next subscription chain starts — a reconnect
  (`QueryManager.resubscribeAll`) or the handle's first subscribe after its last listener left
  (`QueryManager.subscribeToQuery`);
  (d) a subscribe that ends before delivery leaves no registration;
  (e) a value obeys `TG-TTL-001` when it is delivered: a captured value expired on the store clock
  when the fold runs is folded as "no row", as the scan would have left it out, and a live write
  of a record already expired on it is a non-match;
  (f) a paged subscription's window tracks no row that sorts at or before its cursor in
  `TG-SORT-001`'s order: a write
  there takes no slot of the page, and a row moved there leaves it;
  (g) a snapshot with captured writes is repaginated: its rows in `TG-SORT-001`'s order (by key for
  a query with no sort), `has_more`
  raised when the window holds rows past the page, and `next_cursor` after its last row, so
  paging on from it skips no row; `has_more` is never lowered;
  (h) a re-snapshot (`TG-LIVE-004`) is a new snapshot epoch of the same registration: (a) holds per
  epoch, on the wire — the re-snapshot's `QUERY_RESP` precedes every `QUERY_UPDATE` of the
  registration pumped after it — and (b) holds for its capture, which runs the subscribe's buffer,
  fence, fold and close;
  (i) a `QUERY_UPDATE` of the written key carries `stamp`, the timestamp of the LWW put that
  produced it — of any write event with a record, a null-valued put included (its LEAVE is
  stamped); for a server-minted stamp (`StampPolicy::Mint`, every client connection and HTTP
  `/sync` origin) that is the value `OP_ACK.stamps` carries for the op (`TG-LWW-002`), while a
  trusted-origin (`StampPolicy::Verbatim`) write's stamp is its caller's timestamp, has no ack
  counterpart and need not follow the key's apply order; no stage fold drops a stamp — a folded
  entry carries the highest stamp folded into it, and a stamped ENTER+LEAVE is kept as a LEAVE (an
  ENTER when the key enters again) (`TG-LIVE-004`) — while a re-snapshot replaces the stream by an
  unstamped snapshot; other deltas (a promotion, a displacement, an LWW remove, an expiry remove,
  an OR event) carry none — except that an LWW remove's deltas of the written key carry, on the
  subscriptions of the writing connection of a client-origin remove with an id, its
  `OP_ACK.stamps` stamp, and on every other connection's subscriptions none (`TG-LIVE-008`); and
  except the one frame a replayed op's own-only entry stages on each of the replaying connection's
  subscriptions, which is staged with the replay's cover stamp `r` whatever its change type
  (`TG-LIVE-008` (c)) and which, folded with a later delta of the key as any staged entry, reaches
  the wire stamped `r` or higher, with the later row: `r` is no record's timestamp and is in
  `OP_ACK.replayStamps`, not in `OP_ACK.stamps`.
  The writing connection is a subscriber like any other: its window applies its own writes and it
  is sent their `QUERY_UPDATE`s, so its window follows its own writes (a promotion or a
  displacement its own write causes is sent to it); only the `SERVER_EVENT` of a write leaves the
  writer out.
  The mechanism: the subscription's snapshot buffer is active before the subscription is
  registered; while it is active the fan-out records each write in it (the last arrival per key,
  no stamp compared) instead of sending it; when the scan is done the handler closes the buffer
  under its lock, folds what was captured into the snapshot through the same window and
  projection as the live path, and enqueues the snapshot through a reserved channel slot before
  the lock is released. After the scan and the window seed, and before the close, the subscribe
  awaits the lane fence. It resolves once every lane ticket taken before the fence call has been
  given back (consumed or aborted). A write takes its ticket under its key's writer before its
  apply, so every write whose apply completed before the scan read its key holds a ticket taken
  before the fence call. After an apply that returned `Ok`, the write is enqueued when its key has
  a pending lane entry (one enqueued whose delivery has not returned) or its map holds a query
  subscription, the pending entry read first. If it is enqueued, its entry is consumed before the
  close, after every older entry of its key, and it is captured if consumed while the buffer is
  active. If it is not, no older entry of its key was pending and no subscription was registered
  when it was checked, so no older entry of its key is captured after it. The subscriber's own
  write is treated like any write: captured while its buffer is active, delivered live after it.
  So a queued older value cannot be folded over a newer one the scan read whose apply returned
  `Ok`. A `snapshot_only` query does not fence.
  For (b)'s push order, `deliver_mutation` looks the connection's handle up and encodes the
  written key's value (once per projection) before the window lock, and then applies, projects,
  encodes the other keys' values and pushes (or marks) inside `LiveWindow::apply_batch_then`'s
  continuation, which runs under the window's lock — also for an empty batch, which takes the lock
  and runs the continuation with no deltas. Every stage push or mark that a window apply causes for
  its subscription is made inside that apply's continuation, through `handle.stage.push` /
  `handle.stage.mark`; the node shed (`ConnectionRegistry::shed_if_over_budget`) runs after the
  section and only when the continuation pushed or marked, so `push_query_updates` (push and shed)
  is never called inside a continuation. A push made for a delivery whose apply produced no delta,
  or for a subscription with no apply, is made inside the same continuation (through
  `apply_batch_then` with an empty batch), so it is ordered with the window's applies and
  re-snapshots. Inside a continuation only the connection's stage lock is taken: no `.await`, no
  registry, buffer, index or lane lock, and no node shed (`TG-FAN-001`'s `window < stage`).
- **Not claimed:**
  - Cross-node live delivery (TODO-276/277/471/494/850).
  - OR-Map entries as rows: an OR event is a non-match (TODO-993).
  - Store writes that run no query fan-out: the SYNC `ORMAP_PUSH_DIFF` path (TODO-993) and the
    embedding write-back (TODO-1000).
  - Frames of a replaced registration of the same `(connection, query_id)`: a fan-out that
    collected the old registration before `register` replaced it can enqueue an update of the old
    one after the new snapshot. Its write preceded the new registration, so the new snapshot
    already reflects it; (a) is per registration.
  - An expired row on the live path after the snapshot (`TG-TTL-001`'s stated limit, until the
    sweep's LEAVE).
  - A snapshot that says `has_more = true` where a fresh query says false (the client's next page
    is empty): rows past the page removed during the scan are not seen without the store. Never
    the reverse.
  - A limited window refilling from the store: it is seeded from the scanned page and keeps at
    most twice its limit, so a removal can leave the subscriber a row short of a fresh query
    (TODO-1005).
  - A map clear or reset reaching live subscribers (TODO-1003). A live `QUERY_UPDATE` is not
    dropped silently: an update a client cannot take yet waits in its connection's delta stage,
    and a stage that overflows re-snapshots the subscription (`TG-LIVE-004`).
  - The client delivery order on a chunk-capable connection: `QUERY_UPDATE`s may reach the client
    before their snapshot; the `QueryManager` hold applies them after it, and frames of a
    superseded `QUERY_SUB` send are ignored by their wire id (`TG-WS-004`).
  - The order of `SERVER_EVENT` relative to `QUERY_RESP` (TODO-995); the subscriber-path throughput (TODO-996); clients
    older than error routing (TODO-997).
  - The overflow against a running server is shown by `query-snapshot-overflow.test.ts`; its
    resubscribed rows equal every key of the map only because the local scan returns more than
    4096 rows (TODO-1001).
  - A write whose `apply_single_op` returned an error after its change became readable
    (TODO-992) is not enqueued, even when its key has a pending entry. A scan that read it can
    then have an older queued value of its key folded over it; the snapshot holds the older value
    until the client's resend (≥ 10 s) is applied and delivered. The write was not acknowledged,
    so it is not lost.
  - A subscribe that ends without a falsely empty settled view: the timeout and shed answer of (c)
    empties and settles the client's handle until its resubscribe answers. An answer the client
    resubscribes on without applying rows is TODO-1110.
  - A frame of a subscription already in flight when the client sends `QUERY_UNSUB` and a new
    `QUERY_SUB` of the same id is routed by the client to the new one; the server sends none after
    it processed the unsubscribe (`TG-LIVE-006`).
- **Maintaining code:** `service/domain/query.rs` — `QueryRegistry::deliver_mutation`,
  `QueryRegistry::remove_if_same`, `QuerySubscription::apply_and_project`, `subscribe_prefix`,
  `subscribe_tail`, `spawn_subscribe_task`, `QueryRegistry::reserve` / `register_reserved` (the
  capturing registration is installed in the tail, immediately before the scan; the reservation
  captures nothing), `deliver_live_snapshot`, the subscribe guard and the fold;
  `query/delta_buffer.rs`; `query/window.rs` (`LiveWindow::apply_batch`, which the fold, the
  window's first load and each live write share, and `LiveWindow::apply_batch_then`, the
  continuation form a live delivery pushes in, `QuerySubscription::apply_and_project_then`);
  `network/connection.rs` (`ConnectionRegistry::shed_if_over_budget`); `query/sub_index.rs` (a capturing subscription
  is a candidate of every write, `TG-LIVE-005`); the fan-out sites of `service/domain/crdt.rs`
  (`apply_op_under_writer`, `handle_expire_record`, `cover_replay`);
  `service/domain/fanout_lane.rs` (the lane the
  fan-out is delivered from, its tickets and the fence); `network/handlers/websocket.rs`
  (`dispatch_one_message`, the timeout and shed answer of (c)); for (i), `network/delta_stage.rs`
  (the fold's stamp), `network/connection.rs` (`encode_query_update`) and
  `core-rust/src/messages/client_events.rs` (`QueryUpdatePayload.stamp`). Lock order: as
  `TG-FAN-001` states it.
  Citations are line-number-free.
- **Enforcing test:** `a_write_during_the_scan_is_in_the_snapshot_and_no_update_precedes_it`,
  `an_overflow_sends_the_snapshot_then_the_overflow_and_drops_the_subscription`,
  `a_live_subscribe_waits_for_a_full_outbound_queue`,
  `a_live_subscribe_ended_by_the_operation_timeout_is_answered_with_an_overflow`,
  `a_shed_live_subscribe_is_answered_with_an_overflow` (`websocket.rs`),
  `a_disconnect_during_the_scan_frees_the_buffer`,
  `an_unsubscribe_during_the_scan_sends_nothing_and_frees_the_buffer`,
  `a_cancelled_subscribe_leaves_no_registration`,
  `a_subscribe_whose_snapshot_cannot_be_encoded_leaves_no_registration`,
  `the_fold_projects_a_projected_subscription`,
  `an_lww_remove_during_the_scan_leaves_the_snapshot`,
  `an_or_op_on_a_scanned_lww_key_during_the_scan_leaves_the_snapshot`,
  `or_ops_on_a_new_key_during_the_scan_add_no_row`,
  `the_subscribers_own_write_during_the_scan_is_in_the_snapshot`,
  `a_write_right_after_register_is_captured`,
  `a_value_that_expires_before_the_fold_is_not_folded`,
  `a_live_write_of_an_expired_record_is_not_sent`,
  `a_write_before_the_cursor_takes_no_slot_of_the_page`,
  `a_live_update_to_before_the_cursor_leaves_the_page`,
  `a_captured_update_to_before_the_cursor_leaves_the_snapshot`,
  `a_captured_put_into_a_full_page_moves_its_cursor`,
  `a_captured_put_past_a_full_page_raises_has_more`,
  `remove_if_same_drops_the_outer_entry_and_returns`,
  `a_write_applied_before_the_scan_ended_but_still_queued_is_in_the_snapshot`,
  `the_subscribers_own_queued_write_is_in_the_snapshot`,
  `a_write_parked_between_apply_and_enqueue_holds_the_fence`,
  `the_subscribers_own_write_is_captured_while_its_buffer_is_open`,
  `a_newer_write_is_not_folded_under_a_queued_older_one_after_the_last_unsubscribe`,
  `a_write_during_the_scan_that_matches_nothing_leaves_the_snapshot`,
  `a_write_collected_inside_the_close_is_delivered`,
  `a_delivery_parked_between_its_reads_across_the_close_is_delivered`,
  `a_write_during_the_resnapshot_scan_is_in_it`,
  `a_row_moved_out_between_the_resnapshot_scan_and_its_seed_leaves`,
  `a_delivery_parked_at_its_structure_read_loses_nothing_to_the_reset`,
  `a_delivery_routed_before_the_resnapshot_cannot_follow_it`,
  `entries_discarded_at_the_mark_never_follow_the_resnapshot`,
  `the_writer_gets_its_own_live_delta`,
  `an_own_write_entering_a_full_window_sends_the_writer_the_displacement`,
  `an_own_write_leaving_the_window_sends_the_writer_the_promotion`,
  `a_foreign_write_after_own_writes_gives_the_writer_the_fresh_windows_deltas`,
  `the_written_keys_deltas_carry_the_write_stamp`,
  `a_displacement_cannot_be_pushed_before_the_update_it_followed`,
  `a_promotion_cannot_be_pushed_after_the_leave_that_followed_it`,
  `the_apply_hold_runs_between_the_apply_and_the_push`,
  `an_empty_batch_continuation_is_ordered_with_a_reseed`,
  `a_node_shed_runs_with_no_window_lock_held`,
  `a_delivery_with_no_handle_still_moves_the_window` (`query.rs`);
  `deliver_mutation_echoes_the_writer_and_projects` (`crdt.rs`);
  `a_fold_keeps_the_highest_stamp`, `a_stamped_pair_that_would_cancel_keeps_a_leave`,
  `folded_delivery_leaves_the_client_at_the_unfolded_rows` (`network/delta_stage.rs`);
  `the_spliced_query_update_equals_the_named_encoding`,
  `the_spliced_query_update_equals_the_named_encoding_at_every_header_boundary`
  (`network/connection.rs`);
  `a_query_update_without_a_stamp_decodes_to_none`, `a_stamped_query_update_round_trips`
  (`topgun_core::messages::client_events::tests`);
  `the_bound_counts_distinct_keys_of_any_event_kind` (`delta_buffer.rs`);
  `a_batch_ends_where_its_mutations_one_by_one_end`,
  `a_batch_shows_the_page_of_the_values_its_keys_end_with` (`window.rs`);
  `sim_a_subscribe_gets_writes_still_queued_on_the_lane_under_a_partition`
  (`tests/sim_fanout_lane.rs`). Each but the disconnect test was shown red on the mutant the table
  below names. The simulation smokes
  `sim_live_subscribe_converges_under_concurrent_writes` and
  `sim_a_limited_windows_client_view_equals_its_window_under_a_partition`
  (`tests/sim_fanout_lane.rs`) are not enforcers: nothing in the first makes a write land during
  the scan, and nothing in the second makes a delivery park between its apply and its push. Against a running server (a `fault-injection` build that holds a
  live subscribe after its scan): `tests/integration-rust/query-snapshot-overflow.test.ts`, in the
  liveness suite. Its fold case was shown red with the buffer bypassed (`route` skipped, so the
  held writes went out as `QUERY_UPDATE`s before the snapshot), and its overflow case with the
  overflow frame sent before the snapshot.
- **Violation consequence:** a write made while a live query's first result was built is missing
  from it and never reaches the client as a change, so the subscriber holds a stale row for as
  long as the key is not written again; or a change reaches the client before the result it
  belongs to and is overwritten by it.
- **Discovered by:** TODO-985 (the snapshot fence dropped writes made during the scan by their stamp); fixed and catalogued by SPEC-418a. (b)'s push order: SPEC-452c Audit v1 (one window's apply and its push were two critical sections, so two lanes could stage its deltas in the opposite order); fixed and catalogued by SPEC-452c0.
- **Status:** decided, **enforced**.

| Enforcer | What it covers | Where it runs |
|----------|----------------|---------------|
| `a_write_during_the_scan_is_in_the_snapshot_and_no_update_precedes_it` | (a), (b): a write made during the scan is in the snapshot, the snapshot is enqueued on the connection and no update of the query precedes it. Shown red on five trees: the write not routed into the buffer; captured but not folded; a wall-clock fence instead of the capture; only a strictly newer stamp folded; the snapshot returned on the response path instead of enqueued | CI (`cargo test`) |
| `an_overflow_sends_the_snapshot_then_the_overflow_and_drops_the_subscription` | (c), the buffer bound: 4097 distinct keys written during the scan answer with the snapshot followed by `QUERY_SNAPSHOT_OVERFLOW`, drop that registration and keep the same id on another map; a resubscribe holds every row of the map (4101 rows). Shown red on the tree that keeps the registration on overflow, on the one that sends the overflow before the snapshot, and on the one that unregisters the id on every map | CI (`cargo test`) |
| `a_live_subscribe_waits_for_a_full_outbound_queue` | (c), the queue: a live subscribe whose connection's outbound queue is full sends nothing, answers no overflow, holds its connection slot and no scan permit, and stays reserved; once one frame is drained its snapshot follows with no `QUERY_SNAPSHOT_OVERFLOW` and it gives its slot back. Shown red on the tree that answers a full queue with the snapshot and the overflow (`try_reserve`) | CI (`cargo test`) |
| `a_live_subscribe_ended_by_the_operation_timeout_is_answered_with_an_overflow`, `a_shed_live_subscribe_is_answered_with_an_overflow` (`websocket.rs`) | (c), the timeout and shed answer: a live subscribe that the operation timeout ends, or that the load shedder refuses, gets exactly an empty snapshot and then `QUERY_SNAPSHOT_OVERFLOW`; a one-shot query gets nothing on a timeout and `ERROR` 429 when shed. Shown red on the tree that answers nothing, on the one that sends the overflow alone, and (shed) on the one whose answer leaves out `Overloaded` | CI (`cargo test`) |
| `a_subscribe_whose_snapshot_cannot_be_encoded_leaves_no_registration` | (d), an error before the close: the registration is removed by the guard. Shown red on the tree that disarms the guard after every close | CI (`cargo test`) |
| `a_cancelled_subscribe_leaves_no_registration` | (d), cancellation: a subscribe aborted during its scan leaves no registration and its buffer is freed. Shown red on the tree without the subscribe guard | CI (`cargo test`) |
| `an_unsubscribe_during_the_scan_sends_nothing_and_frees_the_buffer` | (d), unsubscribe: an unsubscribe during the scan, then a resubscribe of the same id, leave the held subscribe sending nothing and the newer registration in place. Shown red on the tree whose close does not check that the registration holds its own buffer | CI (`cargo test`) |
| `a_disconnect_during_the_scan_frees_the_buffer` | (d), disconnect: the registration and the map's outer entry are gone and the buffer is freed. No mutant of its own | CI (`cargo test`) |
| `the_fold_projects_a_projected_subscription` | the fold projects captured values as the live path does. Shown red on the tree that folds unprojected values | CI (`cargo test`) |
| `a_live_write_of_an_expired_record_is_not_sent` | (e), the live path: a Verbatim put already expired on the store clock reaches no subscriber, as a fresh one-shot query leaves it out. Shown red on the tree without the expiry check in the fan-out | CI (`cargo test`) |
| `a_write_before_the_cursor_takes_no_slot_of_the_page` | (f): on a page with a free slot, a write before the cursor changes nothing and a later write after it enters; the rows equal a fresh one-shot query from the same cursor. Shown red on the tree whose window ignores the cursor | CI (`cargo test`) |
| `a_live_update_to_before_the_cursor_leaves_the_page`, `a_captured_update_to_before_the_cursor_leaves_the_snapshot` | (f), on the live path and in the fold: a row of the page moved before the cursor leaves it, as a fresh one-shot query from the same cursor shows. Shown red on the tree whose window ignores the cursor | CI (`cargo test`) |
| `a_captured_put_into_a_full_page_moves_its_cursor`, `a_captured_put_past_a_full_page_raises_has_more` | (g): a captured put that pushes the page's last row out, or lands past a full page, gives the snapshot the `has_more` and the cursor position of a fresh one-shot query. Shown red on the tree that does not repaginate, and the second on the tree that repaginates only when a row of the page changed | CI (`cargo test`) |
| `a_batch_ends_where_its_mutations_one_by_one_end`, `a_batch_shows_the_page_of_the_values_its_keys_end_with` (`window.rs`) | the one-pass window the fold, the first load and each live write share: a batch ends where its mutations applied one by one end (checked against the per-row algorithm before it was removed), and past the trim of twice the limit it shows the page of a fresh sort and limit. Shown red on the tree that never sorts and on the tree that skips the window for removals of tracked keys | CI (`cargo test`) |
| `an_lww_remove_during_the_scan_leaves_the_snapshot` | (a), removes: an LWW remove during the scan takes the row out of the snapshot. Shown red on the tree that captures only events with a value | CI (`cargo test`) |
| `an_or_op_on_a_scanned_lww_key_during_the_scan_leaves_the_snapshot` | (a), OR ops: an OR op on a scanned LWW key takes it out. Shown red on the tree that captures a value-less event only for a key in the window | CI (`cargo test`) |
| `or_ops_on_a_new_key_during_the_scan_add_no_row` | (a), OR ops: OR adds and removes on a new key add no row. Shown red on the tree where an OR add routes its value (`crdt.rs`) | CI (`cargo test`) |
| `the_subscribers_own_write_during_the_scan_is_in_the_snapshot` | (a), the subscriber's own write is in the snapshot. Shown red on the tree that skips the writer's connection before routing | CI (`cargo test`) |
| `a_write_right_after_register_is_captured` | (a), the window between register and scan: a write right after register is captured. Shown red on the tree that activates the buffer after register | CI (`cargo test`) |
| `a_value_that_expires_before_the_fold_is_not_folded` | (e): a captured value that expired before the fold is not folded. Shown red on the tree without the TG-TTL-001 check at the fold | CI (`cargo test`) |
| `remove_if_same_drops_the_outer_entry_and_returns` | `remove_if_same` removes only its own registration, drops the emptied outer entry and returns without deadlock. Shown red on three trees: the outer guard held across the outer remove; no outer remove; no buffer identity check | CI (`cargo test`) |
| `the_bound_counts_distinct_keys_of_any_event_kind` (`delta_buffer.rs`) | (c), the bound counts distinct keys of any kind of event. Shown red on the tree that counts every route | CI (`cargo test`) |
| `a_write_applied_before_the_scan_ended_but_still_queued_is_in_the_snapshot` | the fence: an older write of a key is captured during the snapshot while a newer one, which the scan read, is still queued; the fence waits for it and the snapshot holds the newer value. Shown red on the tree without the fence | CI (`cargo test`) |
| `the_subscribers_own_queued_write_is_in_the_snapshot` | the fence, own write: another connection's older write and the subscriber's own newer write of a key are both queued during the scan; both are captured and the subscriber's view ends on its own write. Shown red on the tree without the fence | CI (`cargo test`) |
| `a_write_parked_between_apply_and_enqueue_holds_the_fence`, `…_for_the_subscribers_own_write` | the ticket: a newer write parked between its apply and its enqueue, read by the scan, holds the fence while an older queued value is captured; the snapshot and the view end on the newer value, for another connection's write and for the subscriber's own. Shown red on the tree that takes the ticket at the enqueue | CI (`cargo test`) |
| `the_subscribers_own_write_is_captured_while_its_buffer_is_open` | the subscriber's own write after its scan, with its buffer open, is in the snapshot. Shown red, when the live path still left the writer out, on the tree that tested that exclusion before `route` | CI (`cargo test`) |
| `a_newer_write_is_not_folded_under_a_queued_older_one_after_the_last_unsubscribe`, `a_newer_own_write_…` | the pending-key enqueue: with `W1(k)` queued and the map's last subscription gone, a newer `W2(k)` (from another connection, or from the new subscriber's own) is enqueued, so a new subscriber whose scan read `W2` ends on `W2`. Shown red on the tree that enqueues only when the map holds a subscription | CI (`cargo test`) |
| `a_write_during_the_scan_that_matches_nothing_leaves_the_snapshot` | (b): a write during the scan to a value the filter excludes is captured, so the row the scan read is not in the snapshot. Shown red on the tree whose candidates leave the capturing subscriptions out | CI (`cargo test`) |
| `a_write_collected_inside_the_close_is_delivered`, `a_delivery_parked_between_its_reads_across_the_close_is_delivered` | (b) across the close, as `TG-LIVE-005` lists them | CI (`cargo test`) |
| `sim_a_subscribe_gets_writes_still_queued_on_the_lane_under_a_partition` (`tests/sim_fanout_lane.rs`) | (a), (b), (i) under a fault: on node 0 of three, with nodes 1–2 partitioned, another connection's older and the subscriber's own newer write of each key are queued on parked lanes while a live subscribe scans; the lanes are released while it waits on the fence; no update precedes the snapshot and the view ends at the stored rows; then, partitioned again, the subscriber writes each key once more and each own write reaches it live, stamped with the stored record's timestamp, and its view stays the stored rows. Shown red on the tree without the fence, and on the tree that leaves the writer out of the live delivery (M1) | CI (`pnpm test:sim`) |
| `the_writer_gets_its_own_live_delta` | (b), the writer: a subscribed connection that writes is sent the projected ENTER of its own write. Shown red on the tree that leaves the writer out of the live delivery (M1) | CI (`cargo test`) |
| `deliver_mutation_echoes_the_writer_and_projects` (`crdt.rs`) | (b), (i) through the CRDT service: a subscribed writer gets its own projected `QUERY_UPDATE`, stamped with the stamp its `OP_ACK` carries, and no `SERVER_EVENT` of its write; another subscriber gets both, under its projection, the same stamp on its delta. Shown red on M1 | CI (`cargo test`) |
| `an_own_write_entering_a_full_window_sends_the_writer_the_displacement`, `an_own_write_leaving_the_window_sends_the_writer_the_promotion`, `a_foreign_write_after_own_writes_gives_the_writer_the_fresh_windows_deltas` | (b), the writer's window on `v asc, limit 3`, writer W and observer O both subscribed after six rows were written: each window seeds the first three, a row a write pushes out is retained, and no write moves a row out of a window that retains none to promote, so a fresh one-shot query is the oracle (TODO-1005 cannot fail it). W's own write that enters the full window sends W the displacement LEAVE; W's own write that leaves it sends W the promotion ENTER; after W's own writes a foreign write sends W what it sends O, and both views equal a fresh one-shot query. Each shown red on M1 | CI (`cargo test`) |
| `the_written_keys_deltas_carry_the_write_stamp` | (i), which deltas: the ENTER, UPDATE and LEAVE of the written key carry the stamp its `OP_ACK` carries, and so does the LEAVE of a null-valued put of a held key; a promotion ENTER and a displacement LEAVE carry none; an own LWW remove's LEAVE carries its `OP_ACK.stamps` stamp on the writer's subscription, while an observer's LEAVE of it is unstamped and its pumped frame byte-identical to the unstamped encoding (`0x84`), and an observer whose lagging stage holds an unstamped promotion ENTER of the key followed by that LEAVE is sent nothing. Shown red on three trees: a stamp on every delta of the delivery (M2a, the promotion arm), no stamp (M2b), a stamp only for a record with a value (M2f, the null-put arm); the remove arms on the tree that takes a remove's stamp from its record (the writer's LEAVE unstamped) and on the one that sends the remove's stamp to every subscriber (the observer's frame not byte-identical, its ENTER+LEAVE kept) | CI (`cargo test`) |
| `a_fold_keeps_the_highest_stamp`, `a_stamped_pair_that_would_cancel_keeps_a_leave`, `folded_delivery_leaves_the_client_at_the_unfolded_rows` (`network/delta_stage.rs`) | (i), the fold, as `TG-LIVE-004` lists them | CI (`cargo test`) |
| `the_spliced_query_update_equals_the_named_encoding`, `…_at_every_header_boundary` (`network/connection.rs`) | (i) on the wire: the spliced `QUERY_UPDATE`, with and without `stamp`, equals `rmp_serde::to_vec_named` of the message. Shown red on the tree that omits the payload's arity bump for a stamped frame (M2d) | CI (`cargo test`) |
| `a_query_update_without_a_stamp_decodes_to_none`, `a_stamped_query_update_round_trips` (`topgun_core::messages::client_events::tests`) | (i), compatibility: a `QUERY_UPDATE` without `stamp` decodes to `stamp: None`, and a stamped one round-trips; `cross_lang_compat.rs` still decodes the unstamped fixture | CI (`cargo test`) |
| `a_write_during_the_resnapshot_scan_is_in_it`, `a_row_moved_out_between_the_resnapshot_scan_and_its_seed_leaves`, `a_delivery_parked_at_its_structure_read_loses_nothing_to_the_reset`, `a_delivery_routed_before_the_resnapshot_cannot_follow_it`, `entries_discarded_at_the_mark_never_follow_the_resnapshot` | (h), as `TG-LIVE-004` lists them | CI (`cargo test`) |
| `live-event-loss`, stage arms (`tests/integration-rust`) | (h) on the wire, as `TG-LIVE-004` lists them | CI (`pnpm test:integration-rust`) |
| `sim_live_subscribe_converges_under_concurrent_writes` | not an enforcer: a fault-scenario smoke (partition and heal of the other nodes) that checks the replayed frames end at the stored rows; nothing in it makes a write land during the scan | CI (`pnpm test:sim`) |
| `a_displacement_cannot_be_pushed_before_the_update_it_followed`, `a_promotion_cannot_be_pushed_after_the_leave_that_followed_it` (`query.rs`) | (b)'s push order on a limited window: a delivery on one lane parked between its apply and its push while a delivery of another key on another lane displaces, or removes the promoted, key; the client's rows built from the frames equal the window and a fresh query. Shown red on the tree whose `apply_batch_then` runs its continuation after the window lock is released (the client keeps a key the window does not hold) | CI (`cargo test`) |
| `the_apply_hold_runs_between_the_apply_and_the_push` (`query.rs`) | the continuation's position: the apply hold sees the window locked, the apply's deltas with the written key's `ENTER`, and nothing of the delivery staged yet, while the entry is staged once the delivery returns (the subscriber's channel is kept full). Shown red on the trees that call the hold after the push, before the apply, and outside the window lock | CI (`cargo test`) |
| `an_empty_batch_continuation_is_ordered_with_a_reseed` (`query.rs`) | an empty batch's continuation runs under the window lock, so a `LEAVE` it pushes while a re-snapshot waits for the lock lands in the marked stream and the client ends at the reseeded rows. Shown red on the tree whose empty batch runs the continuation without the lock and on the one that skips it | CI (`cargo test`) |
| `a_delivery_with_no_handle_still_moves_the_window` (`query.rs`) | a delivery to a subscription whose connection is gone from the connection registry still applies to its window, as a twin window predicts. Shown red on the tree that skips the apply when there is no handle | CI (`cargo test`) |
| `sim_a_limited_windows_client_view_equals_its_window_under_a_partition` (`tests/sim_fanout_lane.rs`) | not an enforcer: a fault-scenario smoke (partition and heal of the other nodes around concurrent writes and removes over keys on several lanes) that checks a limited window's replayed frames end at a fresh limited query; nothing in it parks a delivery between its apply and its push | CI (`pnpm test:sim`) |

### TG-LIVE-002: A live search's view converges to a fresh search, whatever the interleaving of its subscribe with writes

- **Scope:** a full-text live search subscription (`SEARCH_SUB`), and the `exact` and `fullText`
  legs of a hybrid live search subscription (`HYBRID_SEARCH_SUB`), served by one node: the
  snapshot (`SEARCH_RESP` / `HYBRID_SEARCH_RESP`), the updates of that registration, and the writes
  to its map. The **view** is the snapshot, then every update of the registration applied in send
  order, an update sent before the response applied after it (as the client's pre-response hold
  does). A **fresh search** is a one-shot `SEARCH` / `HYBRID_SEARCH` of the same query run after
  writes stop and the batch tasks and the hybrid notifier are idle.
- **Statement:** once writes stop and the batch tasks and the notifier are idle, the set of keys in
  the view equals the key set of a fresh search, whatever the interleaving of the subscribe with
  writes, removes, a clear, writes skipped for lack of a subscription, and a population of the
  map's full-text index. In a hybrid search both hold only records that match its `predicate`
  (`TG-SRCH-002` (e)), so one that stops matching leaves and one that begins to match enters. In a full-text view each row also holds the record and the score of the
  last write of its key since the snapshot, and the record the fresh search returns
  (`TG-SRCH-001`). Until then a record may be newer than the score beside it, and right after the
  subscribe an update may show, for the length of one batch, an older record than the snapshot did.
  The mechanism:
  - **Full-text: register, capture, close.** The handler registers the subscription before its
    snapshot, with a capture. Until the close, phase 3 of the batch processor records, for that
    subscription, the last write of each key it processes, a remove as such, instead of scoring and
    sending; a clear drops what was recorded before it and is recorded itself. The close,
    under the `indexes` read guard and then the capture lock, seeds the cache from the snapshot,
    applies a captured clear, and passes every captured write to the live per-key path, scored
    against the current index: a write that matches gives `ENTER` or `UPDATE` against the seeded
    cache, with the captured record. A captured remove is no match, whatever the index says by then:
    if it holds the key again, the write that brought it back is still to be notified and follows by
    itself. Nothing of the registration is sent before the close.
  - **Nobody takes an event it already holds.** A write raises the map's write generation once the
    engine holds it, and its event carries that generation. The index and the replay log keep the
    generation their population started at, read before its scan; a live search keeps its
    `covered_since`, read before its snapshot. So each holds every write up to its value, or a later
    one of the same key (but for the row with an older timestamp of `TG-READ-001`, which a queued
    event no longer repairs), and leaves out an event at or below it: in phase 2, in the log, at the
    close and live. Such an event can still be queued when a later write of its key was skipped, and
    no event would correct what it brings back. A write above the value of a live search is never
    skipped; one above that of the index is queued, or marks the map for a new population.
  - **The record is shared and expires.** A write's value is converted once and held once (`Arc`)
    by its event, the replay log and all captures, and encoded once, for the first update that
    sends it. It carries its expiry and the kind of its map;
    when an update is built, an LWW record that has expired by the store's clock counts as no match
    (`TG-TTL-001`).
  - **Hybrid: register unseeded, seed, reconcile.** The handler registers the subscription
    unseeded. A notifier pass skips an unseeded subscription and marks it as missed (one
    compare-and-swap). After the snapshot the handler seeds the cache and swaps the state to
    seeded; it starts one more pass only when a pass was skipped, so a subscribe on a quiet map
    adds none. Before that swap the handler queues the first answer itself, so nothing of the
    registration is in the queue before it, and nothing passes it on the way
    (`TG-SRCH-002` (g)). Only where the queue has no slot is it returned instead.
  - **Coverage: the index covers the registration.** Each registry keeps per map a count of its
    subscriptions, raised before an insert and lowered after every removal (a token in the
    registry entry), and the write generation from which the map has been covered without a gap
    (`covered_since`, read after the count increment that ended the map's last zero era). The
    observer bumps the map's write generation before it loads the counts (SeqCst on both sides,
    a Dekker pair), so a write skipped for lack of a subscription bumped the generation at or
    before `covered_since`. A subscribe accepts the current index only when the map is
    `Populated` from a start generation at or after `covered_since` and is not flagged; it joins
    a population in flight only when that one started at or after it, waits for an earlier one
    and judges again, and otherwise populates. A subscribe on a covered, populated map starts no
    population.
  - **Replay: a population keeps the writes indexed during it.** While a population of a map
    runs, phase 2 logs what it applies to the old index (the last operation per key, and a
    clear), and the swap applies that population's log to the new index before it is installed.
  - **Cancellation.** A guard removes the registration of a subscribe that answers an error, is
    cancelled by the pipeline timeout, or whose future is dropped; a later registration of the
    same `(connection, id)` is left alone.
- **Not claimed:**
  - The convergence of the hybrid `semantic` leg: the search observer runs before the vector index
    observer, so a pass started by a write's batch can read the vector index before that write's
    upsert (TODO-1030).
  - Cross-node writes: a search subscription sees only the writes of its own node.
  - Score values of keys not written since the snapshot (BM25 statistics move). With `minScore` the
    set of keys can differ too: a key that was not written is not scored again, so it stays out, or
    in, although its score in a fresh search is now on the other side of `minScore`.
  - The full-text `limit` on the live path: live deltas are not windowed.
  - An OR-Map key whose entries have all expired: a write of it is delivered, without a value, until
    the sweep's `LEAVE` (`TG-TTL-001`).
  - The registration of an update that was lost: an update lost on a full outbound queue disconnects the connection
    (`TG-LIVE-003`); the subscription ends and the client's resubscribe is a new one.
  - Index events dropped on a full index queue (the observer's `try_send` of its 10 000-event
    channel), as when an index cannot be written for long (`TG-SRCH-003` (f)). A dropped event also leaves the older record in the view.
    A one-shot search finds the write: the drop marks the map as needing a population.
  - A panic while the live searches of a map are told of a batch (`TG-SRCH-003`, stated limits).
  - A hybrid subscribe that finds the queue of its connection without a free slot: an answer of a pass can
    then come before the first one, which replaces its rows (`TG-SRCH-003`, stated limits).
  - Clients without the pre-response hold of a resubscribe.
  - Frames of a replaced registration of the same `(connection, id)`, or of one that was left and
    opened again under its id.
  - A `Clear` whose phase 3 runs after another partition's batch indexed a key after the clear:
    the close (or, for a closed subscription, the live clear path, as before) sends `LEAVE` for
    that key. Nor a `Clear` made just before a population or a subscribe reads its generation: the
    store raises the generation before it empties the engine, unlike a write (`TG-READ-001`). `Clear`
    has no production caller.
  - Bounds on the capture and the replay log: the capture holds the last write of each distinct key
    of the map written during one subscribe, matching or not, the replay log that of each distinct
    key written during one population. The values stay in memory until the close, once for all
    subscribers, without a limit; neither has an overflow policy (TODO-931, TODO-933).
  - Under writes that overlap every population, a subscribe still populates each time: a
    population a write overlapped does not record the map as populated (`TG-READ-001`, TODO-901).
  - The first subscriber of one kind (text or hybrid) on a map covered only by the other kind
    populates once: each registry keeps its own coverage.
- **Lock order:** `indexes` (read) → a subscription's `capture` (phase 3, the close); `indexes`
  (write) → `replay` (phase 2, the swap); `states` → `replay` (starting a population); `indexes`
  (read) → `states` → `replay` (starting a refill); `reset()`:
  `indexes` (write) → a registry `owners` shard → a registry `subscriptions` shard → a coverage
  mutex (a dropped token), then `states` → `replay`; a registry `owners` shard → a registry
  `subscriptions` shard (every change of a registry entry, which holds the entry's `owners` entry)
  → a coverage mutex (a token dropped by `unregister_by_connection` or `clear`); `register` and
  the two `unregister` calls drop a removed token with no shard held. A coverage mutex is a leaf:
  `register` and `covered_since` release it before they touch anything else, and the write path
  never takes it.
  No path takes `indexes` while it holds a `capture` lock, and `replay` is never held while
  another lock is taken. Verified by review: a deadlock cannot be made deterministic in a test.
- **Maintaining code:** `service/domain/search/mod.rs` — `SearchSubscription::capture`, `WrittenValue`,
  `HybridSearchSubscription::seed`, `notify_key_subscriptions`, `notify_clear_subscriptions`,
  `notify_key`, `SearchService::close_subscribe`, the `SearchSubscribe` arm of
  `SearchService::handle`, `handle_hybrid_search_subscribe`, `notify_hybrid_subscriptions_for_map`,
  `RegistrationGuard`, `TantivyMapIndex::covers`, `ReplayLog::record`,
  `SearchSubscription::covered_since`, `last_op_per_key`, `Populations::ensure` / `start` / `run`,
  `PopGuard`, `replay_onto` and `process_batch`; `service/domain/search/registry.rs` — `MapCoverage`, `CoverToken`,
  `SubscriptionRegistry::register` / `covered_since` / `unregister_if_same` /
  `has_subscriptions_for_map`; the observer's generation bump (`note_write`) and `skip_write`. Citations are
  line-number-free.
- **Enforcing test:** `live_search_write_in_the_window_reaches_the_subscriber`,
  `live_search_remove_in_the_window_leaves_the_view`,
  `live_search_write_in_both_snapshot_and_capture_is_idempotent`,
  `live_search_clear_in_the_window_empties_the_view`,
  `search_answers_and_updates_hold_the_last_written_record`,
  `live_search_captured_remove_leaves_whatever_the_index_says`,
  `live_search_captured_clear_drops_the_writes_before_it`,
  `live_search_write_between_ranking_and_read_ends_in_the_last_value`,
  `live_search_never_sends_a_record_that_has_expired`,
  `live_search_skipped_write_before_registration_is_in_the_snapshot`,
  `live_search_population_during_subscribe_keeps_writes_indexed_meanwhile`,
  `live_hybrid_write_in_the_window_reaches_the_subscriber`,
  `live_hybrid_exact_write_in_the_window_reaches_the_subscriber`,
  `live_hybrid_skipped_write_before_registration_is_in_the_snapshot`,
  `a_cancelled_live_search_subscribe_leaves_no_registration`,
  `live_search_second_subscribe_on_a_covered_map_starts_no_population`,
  `live_search_first_subscribe_after_skipped_writes_populates`,
  `live_search_resubscribe_after_the_last_unsubscribe_populates`,
  `live_search_racing_first_subscribers_both_see_a_skipped_write`,
  `live_hybrid_subscribe_on_a_quiet_map_runs_no_pass`,
  `live_search_rejects_a_populated_index_older_than_its_coverage`,
  `queued_events_older_than_a_skipped_write_change_nothing`,
  `a_queued_clear_older_than_a_skipped_write_empties_nothing`,
  `a_captured_write_the_snapshot_holds_is_not_applied_at_the_close`,
  `a_queued_event_the_population_holds_is_not_replayed_onto_it`,
  `a_clear_the_receiver_holds_is_neither_replayed_nor_applied_at_the_close`,
  `an_event_of_an_unattached_observer_is_never_left_out`, and the replay-log checks of
  `tg_read_001_a_failed_population_answers_errors_and_registers_nothing` and
  `tg_read_001_a_panicked_population_releases_the_map` (`search/mod.rs`). Each was shown red on
  the mutant the table below names. Holds (`DrainHold`) stop the subscribe and the population at
  fixed points, and a counter of `ensure` calls waiting for a population's outcome makes the
  races deterministic. The SeqCst orderings are verified by review: a weaker ordering fails only
  on hardware and interleavings a test cannot force.
- **Violation consequence:** a write made while a live search was being set up — including the
  first subscription on a map, and a write made while the search index was rebuilt — is missing
  from the subscriber's results and never reaches it as a change, so the client holds a stale
  result for as long as the key is not written again.
- **Discovered by:** TODO-1026 (a search subscription registered after its snapshot); fixed and
  catalogued by SPEC-426.
- **Status:** decided, **enforced**.

| Enforcer | What it covers | Where it runs |
|----------|----------------|---------------|
| `live_search_write_in_the_window_reaches_the_subscriber` | full-text: a write between the snapshot and the close reaches the view, and no update of the subscription is sent before its close. Shown red on the tree in the old order (snapshot, seed, register), on the tree whose close drops captured keys, and on the tree that registers first with no capture (an update before the close) | CI (`cargo test`) |
| `live_search_remove_in_the_window_leaves_the_view` | full-text: a remove in the window takes the key out. Shown red on the tree that registers first with no capture (the `LEAVE` is suppressed against the empty cache and the seeding puts the key back) | CI (`cargo test`) |
| `live_search_write_in_both_snapshot_and_capture_is_idempotent` | full-text: a write both in the snapshot and captured gives one `UPDATE` and no `ENTER`. Shown red on the tree that registers first with no capture and on the tree whose close re-scores before it seeds | CI (`cargo test`) |
| `live_search_clear_in_the_window_empties_the_view` | full-text: a clear in the window empties the view. Shown red on the tree whose close ignores a captured clear | CI (`cargo test`) |
| `search_answers_and_updates_hold_the_last_written_record` | the records: of the snapshot, of writes captured during the subscribe (the second of two wins) and of writes after it. Shown red on the tree that sent no record and on the tree whose capture keeps the first write of a key | CI (`cargo test`) |
| `live_search_captured_remove_leaves_whatever_the_index_says` | a captured remove whose key the index holds again gives `LEAVE` at the close, and the write that brought it back its own `ENTER`. Shown red on the tree whose close takes a captured remove for a match | CI (`cargo test`) |
| `live_search_captured_clear_drops_the_writes_before_it` | write, clear, write again: the last record; a key written before the clear and indexed again since is not sent with its old record. Shown red on the tree that sent no record | CI (`cargo test`) |
| `live_search_write_between_ranking_and_read_ends_in_the_last_value` | a write between the ranking and the read of a hit ends in its record once the batch has run. Shown red on the tree that sent no record | CI (`cargo test`) |
| `live_search_never_sends_a_record_that_has_expired` | a captured and a live record that has expired is not sent and leaves the rows it was in; at the last millisecond of its TTL it is sent. Shown red on the tree without the check at the close | CI (`cargo test`) |
| `live_search_skipped_write_before_registration_is_in_the_snapshot`, `live_hybrid_skipped_write_before_registration_is_in_the_snapshot` | coverage: a write skipped after an in-flight population's scan is in the snapshot; the subscribe waits for that population and populates once more. Shown red on the tree whose `ensure` ignores the minimum generation (it joins), and the hybrid one also on the tree whose hybrid handler skips the covering population | CI (`cargo test`) |
| `live_search_population_during_subscribe_keeps_writes_indexed_meanwhile` | replay: a write applied to the old index during a population is in the swapped-in index and in the view. Shown red on the tree whose swap applies no log | CI (`cargo test`) |
| `live_hybrid_write_in_the_window_reaches_the_subscriber`, `live_hybrid_exact_write_in_the_window_reaches_the_subscriber` | hybrid, the `fullText` and the `exact` leg: a write while the subscription is unseeded reaches the view, and no update is sent before the seeding. Shown red on the tree whose handler never starts the reconciling pass and on the tree whose notifier ignores the seed state | CI (`cargo test`) |
| `a_cancelled_live_search_subscribe_leaves_no_registration` | cancellation: an aborted text or hybrid subscribe leaves no registration and a zero coverage count. Shown red on the tree without the guard | CI (`cargo test`) |
| `live_search_second_subscribe_on_a_covered_map_starts_no_population` | cost: a second subscribe on a covered, populated map starts no population and sees the writes enqueued meanwhile. Shown red on the tree whose subscribe always populates | CI (`cargo test`) |
| `live_search_first_subscribe_after_skipped_writes_populates`, `live_search_resubscribe_after_the_last_unsubscribe_populates` | coverage: after a skipped write — on a populated map, or after the last subscription left — the next subscribe populates once and sees it. Shown red on the tree whose subscribe accepts any populated index | CI (`cargo test`) |
| `live_search_racing_first_subscribers_both_see_a_skipped_write` | coverage, two subscribers racing the 0→1 and 1→2 transitions: neither reads the previous era's `covered_since`. Shown red on the tree whose 0→1 transition does not reset `covered_since`, and on the tree whose `ensure` ignores the minimum generation | CI (`cargo test`) |
| `live_hybrid_subscribe_on_a_quiet_map_runs_no_pass` | cost: a hybrid subscribe on a quiet map runs no notifier pass. Shown red on the tree whose handler always starts the reconciling pass | CI (`cargo test`) |
| `live_search_rejects_a_populated_index_older_than_its_coverage` | coverage, the `Populated` arm alone: with the flag clear (as between a skipping write's bump and its flag store), an index populated before the coverage began is not accepted. Shown red on the tree that drops the `covered_since` check from that arm | CI (`cargo test`) |
| `queued_events_older_than_a_skipped_write_change_nothing` | a write and a remove still queued when a later write of the key is skipped: neither the rows nor a fresh search of a subscription opened before the batch go back to them. Shown red on the tree whose phase 2 and on the tree whose live path takes an event it holds | CI (`cargo test`) |
| `a_queued_clear_older_than_a_skipped_write_empties_nothing` | the same for a clear, and a clear nobody holds yet still empties the view. Shown red on the tree whose index and on the tree whose live path takes a clear it holds | CI (`cargo test`) |
| `a_captured_write_the_snapshot_holds_is_not_applied_at_the_close` | an older write of a key captured beside a snapshot that holds the newer one, while the writer of another key is held before it looks for a subscription. Shown red on the tree whose close applies every captured write | CI (`cargo test`) |
| `a_queued_event_the_population_holds_is_not_replayed_onto_it` | a remove and an old text processed while a population that holds the later writes waits for its swap; the map then counts as populated. Shown red on the tree whose log takes every event | CI (`cargo test`) |
| `a_clear_the_receiver_holds_is_neither_replayed_nor_applied_at_the_close` | the same two for a clear, which also takes no later write with it, captured or in its batch. Shown red on four trees: the log or the close takes the clear; a captured clear, or one in a batch, drops the later writes | CI (`cargo test`) |
| `an_event_of_an_unattached_observer_is_never_left_out` | an observer without the service's generation still reaches the index and the subscriber. Shown red on the tree where it gives 0 | CI (`cargo test`) |
| `tg_read_001_a_failed_population_answers_errors_and_registers_nothing`, `tg_read_001_a_panicked_population_releases_the_map` | replay-log bound: a population that ends without a swap leaves no log. Shown red on the tree that keeps it | CI (`cargo test`) |

### TG-LIVE-003: A client connection that loses a live event it is owed is disconnected at that loss

- **Scope:** the live events a client connection is owed on one node: an OR-Map `SERVER_EVENT`
  (`OR_ADD`, `OR_REMOVE`) sent by `broadcast_server_event` (to the map's receivers: the connections
  that query it or follow it, `TG-SYNC-006`), a `SEARCH_UPDATE` / `HYBRID_SEARCH_UPDATE` sent by
  `search::send_to_connection`, and a
  `HYBRID_SEARCH_RESP` of a notifier pass sent by `SearchService::send_answer` (not the first answer
  to a subscribe). A **loss** is an owed event that was not enqueued because the connection's outbound
  queue was full, because more than 16 MiB of answers to live hybrid searches would wait for the
  connection (`TG-SRCH-002` (g); its cause is `channel_full` too, although the queue has room),
  because it could not be encoded, or because the fan-out lane's delivery of its write panicked
  (`TG-FAN-001`; every receiver of the write's map loses it). A `QUERY_UPDATE` and
  an LWW `SERVER_EVENT` (`PUT`, `REMOVE`) are out of scope (`TG-LIVE-004`) but for these causes: a
  lane panic (`fanout_failed`), a `SERVER_EVENT` that cannot be encoded and a re-snapshot whose scan
  fails or whose frame cannot be encoded (`encode_failed`), which disconnect as a loss does; and an
  LWW `SERVER_EVENT` that the delta stage cannot keep (`stage_overflow`, `TG-LIVE-004`), signalled
  through the same path.
- **Statement:**
  - (a) A loss cancels the client connection at the first loss, whatever the consecutive-drop count
    and `slow_consumer_drop_threshold` (also when it is `0`). The client reconnects, resubscribes
    its live queries and searches and re-syncs its maps, so its views equal a fresh query again
    once writes stop.
  - (b) The signal is the connection's cancellation token, not a queue slot, so it cannot itself
    be lost.
  - (c) At most one `WARN` (`a live event owed to a subscriber was lost; disconnecting it so it
    reconnects and resyncs`, with `conn_id`, `cause`, `dropped_total`) and one
    `topgun_live_event_loss_disconnects_total{cause}` increment per connection (a `swap` on the
    connection's owed-loss flag); none for a connection cancelled before by another path. The
    counter's four series (`channel_full`, `encode_failed`, `fanout_failed`, `stage_overflow`) are
    registered at zero when the connection registry is built. An encoding error is also logged at `ERROR` with map and key.
  - (d) A cluster-peer connection is never cancelled by it.
  - (e) After the loss the owed sites encode and enqueue nothing more for that connection, except a
    send that read the flag before it was set. The flag is set only by `owed_event_lost`: a
    connection cancelled by another path (the reaper, a device takeover, the 256-drop threshold of
    a best-effort push) still has owed events encoded and enqueued until its first owed loss or its
    removal from the registry.
  - (f) A client connection whose writer task ends — a socket write error, a written `Close`, a
    panic inside the writer, or an abort — is cancelled at that end, so its read loop ends and its
    teardown removes it from the registry with its live queries and searches, and its client sees
    its socket close and reconnects and resyncs as after (a) (that client half is the one (a)'s
    `live-event-loss` enforces; the enforcers of (f) prove the server half, up to the socket
    close). An owed event that the ended writer did not write, or that reaches the connection
    after its writer ended, is lost with the connection and is not counted as a loss. On the exits
    that close the socket's write half, the cancel comes before that close, so a close that never
    completes (a client that stopped reading) does not keep the connection registered: it is
    cancelled at once and torn down once the teardown's 2 s writer join gives up. A writer that
    ended by a panic is logged at `ERROR` (`the writer task of a client connection panicked; the
    connection is closed`, with `conn_id`) when the teardown joins it. Only client connections run
    a writer task, so (f) never cancels a cluster peer.
- **Not claimed:**
  - Convergence during sustained overload: a subscriber slower than the write rate is disconnected
    again after each reconnect, and its views converge once the burst ends. Each cycle costs the
    server one full resync of the connection (every live query's snapshot, every live search's
    snapshot, one `SYNC_INIT` per map).
  - A prompt, clean close: for a client that still reads, the socket is closed at least 2 s after
    the loss, by an abort of the writer task after its join timeout, with no WebSocket Close frame;
    for a client that stopped reading, nothing bounds the server-side close (the client's 15 s
    heartbeat closes it from its side) (TODO-1019); every teardown whose writer is still running
    when the read loop ends waits for the writer's 2 s join timeout because `drop(handle)` does not
    close the channel the registry still holds (TODO-1019).
  - When the teardown after (f) begins: at once while the read loop waits for a frame, for a free
    dispatch permit (`MAX_IN_FLIGHT` requests of its connection in flight) or for a frame's subscribes
    to be handed on (`TG-LIVE-006`), but not while it handles a `DEVICE_HELLO`, a token refresh or an
    apply ack, which it does inline. In the two waits after a frame it reads no further one, so it
    sees a client's close, or the end of its socket, only after the wait. The teardown itself
    removes the connection without waiting for its requests in flight (`TG-WS-005`). Owed events
    dropped meanwhile are not counted; which of the causes
    ended the writer: no metric tells them apart, and only a panic is logged (above).
  - An owed send that read the flag before a concurrent loss set it may still be enqueued after the
    loss; response-path frames (snapshots, acknowledgements) after the loss are not suppressed.
  - Apply-coverage (`CLIENT_APPLY_ACK`) across the gap (TODO-1017); cross-node live delivery (none
    exists); the HTTP `/sync` transport.
  - Event Journal, counter, topic and partition-map pushes: unchanged, best effort with the 256-drop
    threshold. A journal event reaches a subscriber at most once: after that disconnect the client
    asks for its journal subscriptions again, and what was pushed meanwhile does not come.
  - The search service's internal index-event queue, which drops on saturation before any outbound
    send (TODO-1016).
  - An outbound queue head-age metric (TODO-931). The queue's depth is
    `topgun_outbound_queue_depth_max` (`TG-LIVE-004`).
  - An owed loss that occurs after the read loop of its connection ended is not counted as a loss
    disconnect: the token is already cancelled (as for (c)'s connection cancelled before by another
    path). A re-snapshot in flight at a clean close is counted `abandoned`.
- **Maintaining code:** `network/connection.rs` — `ConnectionHandle::try_send_owed`,
  `ConnectionHandle::owed_event_lost`, `ConnectionHandle::owed_closed`,
  `ConnectionRegistry::send_owed_to_connections`, the loss metric's registration in
  `ConnectionRegistry::new`; `service/domain/crdt.rs` — `broadcast_server_event` (its OR-Map
  route);
  `service/domain/query.rs` — `QueryService::resnapshot_failed`; `service/domain/search/mod.rs` —
  `send_to_connection`, `notify_key`, `SearchService::close_subscribe`, `SearchService::send_answer`;
  `network/handlers/websocket.rs` — `outbound_task` (its exit guard), `handle_socket`'s cancel of
  the connection token at read-loop exit. Citations are line-number-free.
- **Enforcing test:** `an_owed_event_lost_on_a_full_queue_disconnects_at_the_first_loss`,
  `a_loss_between_successful_sends_disconnects`, `a_threshold_of_zero_does_not_spare_an_owed_loss`,
  `a_draining_subscriber_is_never_disconnected_by_owed_events`,
  `an_owed_success_resets_the_broadcast_drop_streak`,
  `a_cluster_peer_is_not_disconnected_by_an_owed_loss`, `an_owed_loss_signals_once_per_connection`,
  `an_encode_failure_disconnects_a_client`, `send_owed_to_connections_disconnects_only_the_full_target`,
  `the_loss_metric_is_registered_at_zero_for_both_causes`,
  `characterization_a_parked_sender_is_released_by_the_receiver_drop_not_by_cancel`
  (`network/connection.rs`);
  `an_or_server_event_lost_on_a_full_queue_disconnects_the_subscriber`,
  `the_writer_is_not_disconnected_by_its_own_full_queue`,
  `after_a_loss_no_owed_event_is_encoded_or_sent_to_that_connection` (`service/domain/query.rs`);
  `a_search_update_lost_on_a_full_queue_disconnects_the_subscriber`,
  `a_hybrid_search_update_lost_on_a_full_queue_disconnects_the_subscriber`,
  `the_whole_answers_that_wait_for_a_connection_are_bounded`,
  `an_answer_to_a_search_that_was_left_ends_no_connection`
  (`service/domain/search/mod.rs`); `every_writer_exit_cancels_its_connection`,
  `a_connection_whose_writer_fails_is_torn_down_with_its_subscriptions`,
  `a_writer_panic_is_logged_at_error_with_its_connection` (`network/handlers/websocket.rs`); the integration test `live-event-loss` (real server, a
  `TopGunClient` subscriber forced to miss events ends with the query view of a fresh query and the
  search key set of a fresh search). Each unit test was shown red on the mutant the table below
  names.
- **Violation consequence:** a subscriber that drains more slowly than the writers, without
  stalling completely, loses live events with no signal and holds a query or search view that no
  fresh query gives, until each affected key is written again.
- **Discovered by:** TODO-1004 (a live query stopped short of the written keys with no disconnect);
  fixed and catalogued by SPEC-423; a connection whose writer ended stayed a silent target
  (TODO-1105); fixed by SPEC-445.
- **Status:** decided, **enforced**.

| Enforcer | What it covers | Where it runs |
|----------|----------------|---------------|
| `an_owed_event_lost_on_a_full_queue_disconnects_at_the_first_loss`, `a_loss_between_successful_sends_disconnects` | (a): the first loss disconnects, also between successful sends. Shown red on the tree whose owed send keeps the threshold semantics | CI (`cargo test`) |
| `a_threshold_of_zero_does_not_spare_an_owed_loss` | (a): a threshold of `0` does not disable it. Shown red on the tree whose loss path returns without cancelling at threshold `0` | CI (`cargo test`) |
| `an_or_server_event_lost_on_a_full_queue_disconnects_the_subscriber` | (a), the `SERVER_EVENT` site alone, now for an OR-Map event (an LWW one on the same full queue is staged, `TG-LIVE-004`). Shown red, before LWW events were staged, on the tree whose `broadcast_server_event` sends best effort again | CI (`cargo test`) |
| `an_or_event_goes_to_the_channel_and_an_lww_event_to_the_stage` (`service/domain/crdt.rs`) | the route: an OR-Map event goes into the channel, is not staged, and on a full queue disconnects; an LWW one is staged. Shown red on the tree that stages OR events too | CI (`cargo test`) |
| `a_search_update_lost_on_a_full_queue_disconnects_the_subscriber`, `a_hybrid_search_update_lost_on_a_full_queue_disconnects_the_subscriber` | (a), the search sites (batch task, hybrid notifier). Shown red on the tree whose `send_to_connection` ignores a full queue again | CI (`cargo test`) |
| `an_owed_loss_signals_once_per_connection`, `an_encode_failure_disconnects_a_client` | (c): one count per connection, none after another cancel; an encoding error counts as `encode_failed`. Shown red on the tree that logs and counts every loss | CI (`cargo test`) |
| `the_loss_metric_is_registered_at_zero_for_both_causes` | (c): every cause's series present at zero, `stage_overflow` included. Shown red on the tree without the registration, and on the tree that does not register `stage_overflow` | CI (`cargo test`) |
| `a_cluster_peer_is_not_disconnected_by_an_owed_loss` | (d). Shown red on the tree whose loss path cancels a peer | CI (`cargo test`) |
| `every_writer_exit_cancels_its_connection` (`network/handlers/websocket.rs`) | (f) on every exit path, both framings, including a close that never completes after a write error or a written `Close` (cancelled while the writer is still parked on it). Shown red on the tree without the exit guard (every arm), on the tree that cancels only on the paths that reach the close (the early return of the drain, the panic and the abort arms), on the tree that guards only the whole-message writer (every chunked arm), and on the tree that cancels after the close instead of before it (the never-completing close arms) | CI (`cargo test`) |
| `a_connection_whose_writer_fails_is_torn_down_with_its_subscriptions` (`network/handlers/websocket.rs`) | (f) end to end on a real socket: panic and error, both framings, with S's LWW, OR-Map and search registrations and its PINGs, within 2 s; with a close of the failed write half that never completes, cancelled within 2 s and torn down within 5 s. Shown red on the tree without the exit guard, whose run shows S still registered with both query subscriptions in every cell: uncancelled and with no owed loss in the four cells whose close completes, and in the two never-completing close cells cancelled only after about 4 s, by an owed loss of cause `channel_full` on its undrained queue; and on the tree that cancels after the close instead of before it, in the never-completing close cells | CI (`cargo test`) |
| `a_writer_panic_is_logged_at_error_with_its_connection` (`network/handlers/websocket.rs`) | (f): a writer joined after a panic is logged at `ERROR` with its `conn_id`; one that ended cleanly is not | CI (`cargo test`) |
| `after_a_loss_no_owed_event_is_encoded_or_sent_to_that_connection` | (e), the loss now of an OR-Map `SERVER_EVENT`. Shown red on the tree whose `deliver_mutation` drops the flag check | CI (`cargo test`) |
| `an_owed_success_resets_the_broadcast_drop_streak`, `a_draining_subscriber_is_never_disconnected_by_owed_events`, `the_writer_is_not_disconnected_by_its_own_full_queue`, `send_owed_to_connections_disconnects_only_the_full_target` | the best-effort pushes keep their streak; a draining subscriber and the writer are never disconnected; only the full target is. The streak test was shown red on the tree whose owed success does not reset the streak | CI (`cargo test`) |
| `live-event-loss` (`tests/integration-rust`) | end to end: a blocked `TopGunClient` subscriber, with LWW map events and query updates staged (`TG-LIVE-004`), misses an OR-Map `SERVER_EVENT` of a map it holds a query of (not staged; the test writes them until the loss and requires it to be the only loss, of cause `channel_full`), is disconnected with those entries still staged, reconnects and ends with a fresh query's rows and a fresh search's key set; on the build before this invariant the same test, with an intermittently draining subscriber, ended with a query view unlike a fresh query in 5 of 10 runs, with no disconnect | CI (`pnpm test:integration-rust`) |

### TG-LIVE-004: A live query's update owed to a slow client is folded or re-snapshotted, never lost silently and never a disconnect; an LWW map event is folded, or lost only with a disconnect

- **Scope:** the `QUERY_UPDATE`s `QueryRegistry::deliver_mutation` owes a client connection on one
  node, the LWW `SERVER_EVENT`s (`PUT`, `REMOVE`) `broadcast_server_event` owes it as a receiver of
  the map, by a query or as a follower (`TG-SYNC-006`), the
  connection's delta stage (`network/delta_stage.rs`), and the re-snapshots of its live queries.
  OR-Map `SERVER_EVENT`s and live-search updates stay under `TG-LIVE-003`.
- **Statement:**
  - A row delta owed to a client connection is either sent, or folded into a newer delta of the
    same (registration, key), or discarded together with its whole stream when that stream is
    re-snapshotted, or dropped from its registration's mark until that re-snapshot's close, or
    dropped because its registration was removed or replaced, or dropped with its connection
    (also when the connection is disconnected for its map events, below). A delta whose value
    cannot be encoded marks its stream for re-snapshot. A full outbound queue never disconnects the
    connection for a `QUERY_UPDATE`.
  - The fold of an undelivered entry with a new delta of the same key, in place, by presence: the
    entry records whether the client held the key before its first delta (not after an ENTER;
    after an UPDATE or a LEAVE it is taken as held, also for a stamped confirm LEAVE
    (`TG-LIVE-008`), which may be sent for a key the client does not hold), whether it holds it after its latest delta (after an ENTER
    or an UPDATE, not after a LEAVE), the latest value, and the highest stamp folded into it (an
    unstamped later delta keeps the earlier stamp). It is pumped as ENTER when the client did not
    hold the key before and holds it after, UPDATE when it held it before and after, LEAVE when
    it held it before and not after, and — when it held it neither before nor after — as a LEAVE
    carrying the highest stamp if a delta folded into it carries one, else not at all (no entry:
    the slot is cancelled, and a later delta retakes it as a new entry with its own presence and
    stamp). For unstamped deltas this is the pairwise table: ENTER+ENTER, ENTER+UPDATE →
    ENTER(new); ENTER+LEAVE → no entry; UPDATE+ENTER, UPDATE+UPDATE, LEAVE+ENTER, LEAVE+UPDATE →
    UPDATE(new); UPDATE+LEAVE, LEAVE+LEAVE → LEAVE, and every longer unstamped sequence folds as
    those pairs applied in turn. A stamped ENTER+LEAVE → LEAVE with the highest stamp; such a LEAVE
    followed by ENTER → ENTER with the highest stamp, followed by LEAVE → LEAVE (an UPDATE cannot
    follow it: a window sends none for a key it does not show). So no fold drops a stamp
    (`TG-LIVE-001`(i)); only an unstamped entry that ends absent → absent is cancelled, counted as
    `result="cancelled"` in `topgun_live_stage_folds_total`, every other fold as
    `"replaced"`. An entry that begins with a confirm LEAVE of a key the client does not hold and
    is followed by an ENTER before the pump is pumped as an UPDATE carrying the highest stamp — an
    UPDATE of a key the client does not hold, which the client upserts. A client that upserts on ENTER and UPDATE and removes on LEAVE, a LEAVE of a key
    it does not hold being a no-op, ends at the rows the unfolded deltas give.
  - A re-snapshot `QUERY_RESP` carries the registration's `query_id` and no `code`, and precedes the
    registration's later updates on the wire: no entry of the stream is pumped until the frame's
    last chunk is written (`TG-LIVE-001`(h)).
  - The stages of all client connections have a node budget of 1 GiB. It is soft: the in-flight
    re-snapshots count and are never shed, and pushes racing one shed may pass it. A push over it
    re-snapshots the connection with the most staged query-stream bytes first.
  - An LWW `SERVER_EVENT` owed to a client connection is either sent, or folded into the
    undelivered events of the same (map, key), or lost with an owed-loss disconnect
    (`stage_overflow`, through `TG-LIVE-003`'s signal): when the stage is past a bound and no query
    stream holds an entry, at the fifth map-event-driven shed of the connection within 10 s, or at
    the node budget's second step; or dropped with its connection. The fold keeps, per key, the
    last `PUT` and the last `REMOVE` folded into it, in the order they arrived (at most two frames:
    `PUT`+`PUT` → `PUT`(new); `REMOVE`+`REMOVE` → `REMOVE`(new); `PUT`+`REMOVE` → [`PUT`,
    `REMOVE`]; `REMOVE`+`PUT` → [`REMOVE`, `PUT`(new)]; a two-frame entry followed by an event keeps
    its frame of the other kind, then the event); the entry's frames are pumped in that order, a
    `PUT` without a record changes no entry it is folded into. A client that merges a `PUT` (the
    higher stamp wins, an equal value with a lower stamp is adopted), forgets the key on a `REMOVE`
    unless it has a pending put of it (the set of pending puts held fixed while the events are
    delivered), and holds a record whose stamp is below the events' or whose value no event of the
    key carries, ends at the record the unfolded events give, for server-minted stamps. Those rise
    along one key's events: every client origin is stamped by the server (`StampPolicy::Mint` in
    `CrdtService::handle_client_op` and `handle_op_batch`) under the key's writer, after it is
    acquired (`apply_op_under_writer`), and a fan-out lane delivers one key's entries in the order
    they were enqueued (`TG-FAN-001`); a write the server applies is the newest of its key, so no
    event of a write that lost to a newer stamp is sent.
  - The stage drops a staged delta or map event with no disconnect counted for it only in these
    cases, each counted in `topgun_live_stage_dropped_total{reason}` (registered at zero): a push
    after its connection's owed loss (`after_loss`, until the connection closes), a loss on a stage
    with no connection to signal (`no_owner`, also logged at `ERROR`), and a cluster peer's map
    events at a bound (`peer_overflow`, logged at `WARN`): a cluster peer takes no owed loss
    (`TG-LIVE-003`(d)), so its stage never enters the lost state, and the rate limit and the node
    budget's second step never choose it. A `peer_overflow` drop has no disconnect or resync behind
    it, so a subscribing peer's replica would diverge, counted only. That is tolerable only because
    no cluster peer holds a query subscription today: every connection the server registers
    outside tests is a client (`network/handlers/websocket.rs`). A future peer subscription must
    revisit this rule.
- **How it is enforced:** each client connection owns a stage with one stream per installed
  registration, keyed by the query id and the registration's allocation (held by `Weak`, so the
  address is not reused while the stream lives). A subscribe's close installs it under the buffer
  lock; an unsubscribe, a replacing subscribe and a removal by identity discard it; a push with no
  installed stream is dropped. A stream holds one entry per key, insertion-ordered (`indexmap`, a
  back map that takes inserts and a reversed front map the pump pops, a cancelled entry a
  tombstone), so a fold, a cancellation and a pump are O(1) amortized. Streams with entries are
  pumped round-robin, one entry per turn, while the channel has more than a quarter of its slots
  free; the pump runs on the pushing thread after its insert, in the writer task before every await
  of the queue and after each gap, and when a hold is released, all under the stage lock, so no
  wake-up is lost. A push that takes the stage past 20 000 entries or 64 MiB (an entry is charged
  its value's bytes plus 128, an in-flight re-snapshot its encoded size plus 128) discards the
  stream with the most entries (ties: the lowest registration id), the pusher's included, and marks
  it: from the mark it drops pushes and is held, and a request goes to the query service's drain
  (one in flight per connection, the others in order). The re-snapshot awaits a channel slot
  (cancelled with the connection), activates the buffer, marks the subscription capturing
  (`TG-LIVE-005`), resets its window, scans as the subscribe does, seeds, awaits the lane fence and
  closes as the subscribe does, through its slot, as `OutboundMessage::Resnapshot`: the close ends
  the drop, and the writer releases the hold once the frame's last byte or `CHUNK` is written. A
  scan buffer overflow sends one coded `QUERY_SNAPSHOT_OVERFLOW` and removes the registration; a
  scan or encode failure removes it and disconnects the client (`TG-LIVE-003`). After a push that
  takes the node over its budget, with the pusher's stage lock released, one shed at a time marks
  every stream that holds entries of the connection with the most staged query bytes, then of the
  next, until the node is within the budget. An LWW `SERVER_EVENT` is encoded once by
  `broadcast_server_event` and staged, as a shared frame, in a map-event stream of each target's
  stage (one per map, keyed by the record key, the same insertion-ordered maps), pumped round-robin
  with the query streams, one frame per turn; OR-Map events go to the channel. Map-event slots
  count in the stage's 20 000 entries and 64 MiB (a slot is charged its frames' bytes plus 128),
  but the victim of a bound is always a query stream; with none left the connection takes the owed
  loss and its stage drops every entry and every later push. A shed event of a connection (one
  overflow, or one node-shed step on it) is map-event driven when its map-event slots hold at least
  half of a bound (10 000 slots or 32 MiB); the connection keeps the times of its last four, and the
  fifth within 10 s takes the owed loss instead of its re-snapshots; the node shed's first step on
  a connection counts as one of its shed events. A bound passed only with an in-flight
  re-snapshot's charge, which is never shed, is waited out: map events are dropped only when the
  staged entries alone pass it, and only such an overflow counts toward the rate limit (one passed
  with the in-flight charge still re-snapshots its victim, uncounted). Both steps of the node
  shed run only while the node's staged bytes alone, without the in-flight re-snapshots (tracked
  as their own sum), pass the budget: while the node is over its budget only by in-flight
  re-snapshot bytes, nothing is shed, counted or disconnected, so the node can stay over its budget
  by at most its in-flight sum (at most one re-snapshot per connection). Once no connection holds
  a query-stream entry, the second step disconnects the client connection with the most staged
  map-event bytes (ties: the lowest connection id). Lock
  order: as `TG-FAN-001` states it; the owed loss is signalled after the stage lock is released.
- **Not claimed:**
  - Convergence under a sustained `QUERY_UPDATE` overload: each overflow costs one re-snapshot of
    one subscription, with no limit.
  - A client showing limit ± 1 rows of a sort+limit window while a displacement's ENTER and LEAVE
    are delivered apart.
  - The outbound channel's head age.
  - OR-Map `SERVER_EVENT`s are not staged: a reader too slow for them, or for its live-search
    updates, is still disconnected by them (`TG-LIVE-003`).
  - A client whose record of a key carries a stamp at or above a folded event's (its own write,
    stamped by a client clock ahead of the server's) and the value of a `PUT` that the fold
    replaced: the unfolded delivery adopts that `PUT` and then takes the next one, the folded one
    keeps the client's record. For `Verbatim` (caller-supplied) stamps that arrive out of stamp
    order, the folded events can leave the client at a different record than the unfolded ones.
    Neither delivery is shown to give the server's record then.
  - The order between a `SERVER_EVENT` and the `QUERY_RESP`/`QUERY_UPDATE`s of the same write
    (TODO-995), and between a push-diff `SERVER_EVENT` and a staged one of the same key.
  - Convergence while map events keep a connection's stage at half a bound: its fifth shed within
    10 s disconnects it, and it reconnects and resyncs as after any owed loss.
  - A lane panic still disconnects (`TG-LIVE-003`, `fanout_failed`).
  - Staging while an in-flight re-snapshot is charged above the stage's 64 MiB: until its
    frame is written, every push that gives a query stream an entry marks that stream again, so
    the connection's live queries are re-snapshotted one after another instead of staged; its map
    events stay staged, and are dropped (the owed loss) only when they pass a bound on their own.
  - The order between an OR-Map `SERVER_EVENT` and an LWW one of the same map: an OR event goes
    straight into the channel and can reach a subscriber before an LWW event applied earlier that
    waits in the stage. Each key's events keep their order, so each key converges.
  - A re-snapshot is not re-authorized (read authorization is map-level at subscribe); a shed of
    many connections starts many re-snapshots, each a capturing candidate of every write of its map
    during its scan; a re-snapshot waiting for its slot keeps its connection's handle until the
    connection is cancelled; a re-snapshot recomputes `cursorStatus` at its own time; a
    `_paginated` handle loses its `loadMore` pages, and a live handle its pending local rows, as on a
    reconnect (TODO-1058, TODO-1059).
- **Maintaining code:** `network/delta_stage.rs`; `network/connection.rs` —
  `OutboundMessage::Resnapshot`, `ConnectionHandle::stage`, `ConnectionRegistry::push_query_updates`,
  `ConnectionRegistry::push_map_events` and their shed, `sample_stage_gauges`;
  `service/domain/crdt.rs` — `broadcast_server_event` (its LWW route); `network/handlers/websocket.rs` — `outbound_task`,
  `interleaving_writer`, `Interleave::take`, `send_releasing`; `service/domain/query.rs` —
  `deliver_mutation`, `deliver_live_snapshot`, `resnapshot`, `start_resnapshot`, `resnapshot_drain`,
  `handle_query_unsubscribe`, `subscribe_prefix`, `subscribe_tail`. Citations are line-number-free.
- **Enforcing test:** `the_fold_table_is_total`,
  `folded_delivery_leaves_the_client_at_the_unfolded_rows`, `a_fold_keeps_the_highest_stamp`,
  `a_stamped_pair_that_would_cancel_keeps_a_leave`,
  `a_short_stream_is_not_queued_behind_a_long_one`,
  `a_push_of_a_replaced_registration_lands_nowhere`, `a_push_into_an_idle_channel_is_sent_at_once`,
  `a_push_after_the_writer_drained_sends_its_own_entry`, `the_release_of_a_hold_pumps`,
  `a_marked_stream_drops_its_pushes_until_the_close`,
  `an_in_flight_resnapshot_is_charged_until_it_is_written`,
  `the_largest_stream_is_the_victim_of_an_overflow`, `one_request_is_in_flight_per_connection`,
  `the_stage_series_are_registered_at_zero`,
  `a_dropped_connection_returns_its_share_of_the_node_sums`,
  `the_node_budget_sheds_the_connection_with_the_most_bytes`,
  `pushes_that_shed_at_once_both_return`,
  `the_map_event_fold_keeps_the_last_put_and_the_last_remove_in_order`,
  `folded_map_events_leave_the_client_at_the_unfolded_record`,
  `a_remove_then_put_is_pumped_remove_first`,
  `map_events_alone_at_a_bound_disconnect_the_connection`,
  `the_victim_of_an_overflow_is_always_a_query_stream`,
  `the_fifth_map_driven_shed_within_the_window_disconnects`,
  `the_node_budget_disconnects_the_connection_with_the_most_map_bytes`,
  `an_in_flight_resnapshot_alone_over_the_bound_is_waited_out`,
  `in_flight_resnapshots_over_the_node_budget_disconnect_no_one`,
  `the_fifth_map_driven_node_shed_within_the_window_disconnects`,
  `a_cluster_peers_map_events_are_dropped_and_counted_never_lost`,
  `a_loss_with_no_connection_and_the_pushes_after_it_are_counted`,
  `an_empty_put_folded_into_an_entry_changes_and_counts_nothing`,
  `overflows_of_the_in_flight_charge_alone_do_not_count_toward_the_rate_limit`,
  `the_node_budget_sheds_nothing_for_in_flight_bytes_alone` (`network/delta_stage.rs`);
  `an_or_event_goes_to_the_channel_and_an_lww_event_to_the_stage`,
  `client_writes_of_one_key_are_broadcast_with_rising_stamps` (`service/domain/crdt.rs`);
  `a_live_update_on_a_full_queue_resnapshots_the_subscriber`,
  `a_failed_encode_resnapshots_every_subscription_that_shares_the_value`,
  `a_write_during_the_resnapshot_scan_is_in_it`,
  `a_row_moved_out_between_the_resnapshot_scan_and_its_seed_leaves`,
  `a_delivery_parked_at_its_structure_read_loses_nothing_to_the_reset`,
  `a_delivery_routed_before_the_resnapshot_cannot_follow_it`,
  `entries_discarded_at_the_mark_never_follow_the_resnapshot`,
  `one_resnapshot_runs_per_connection_at_a_time`,
  `a_resnapshot_close_whose_registration_is_removed_meanwhile_sends_nothing`
  (`service/domain/query.rs`); `a_held_update_is_written_after_the_last_chunk_of_its_resnapshot`
  (`network/handlers/websocket.rs`); the stage arms of
  `live-event-loss` (`tests/integration-rust`); `Q12` of `QueryManager.test.ts` (`packages/client`).
- **Violation consequence:** a subscriber that reads more slowly than its live queries change is
  disconnected and resynced over and over, or holds a view no fresh query gives; or a stale update
  reaches it after a fresh snapshot and its view regresses.
- **Discovered by:** TODO-931 (D5 of `EPHEMERAL_CLASS.md`: the interim disconnect of `TG-LIVE-003`);
  fixed and catalogued by SPEC-433e.
- **Status:** decided, **enforced**.

| Enforcer | What it covers | Where it runs |
|----------|----------------|---------------|
| `the_fold_table_is_total`, `folded_delivery_leaves_the_client_at_the_unfolded_rows` | the fold: its nine unstamped pairs, driven through the stage's own fold and pump, and a proptest over a window's deltas, each stamped or not (stamps rising in push order), and any interleaving of reads (the client model's rows equal the unfolded delivery's, no delta reaches a client state it could not have been sent in — a LEAVE of a key the client does not hold only when it is stamped — over a window's deltas, which hold no confirm entry, so an UPDATE of a key the client does not hold there comes only from a wrong fold (M2g); a confirm entry's UPDATE of such a key is outside this proptest's domain and is enforced by `a_confirm_entry_folds_as_a_stamped_leave` under `TG-LIVE-008` — and, per key, the highest stamp delivered equals the highest stamp pushed). Both shown red on the tree that folds an **unstamped** ENTER+LEAVE into LEAVE (`Entry::fold` never cancels and marks an entry that ends absent → absent as held before); the proptest's stamp assertion red on the tree whose fold takes the later delta's stamp (M2c) and on the tree that cancels a stamped absent → absent entry (M2e); the tree that pumps a kept LEAVE followed by an ENTER as an UPDATE (M2g) red through the oracle (an UPDATE of an absent key) | CI (`cargo test`) |
| `a_fold_keeps_the_highest_stamp` | a stamped UPDATE then an unstamped LEAVE pump a LEAVE with the first stamp; two stamped deltas, the higher pushed first, keep the higher. Shown red on both arms on the tree whose fold takes the later delta's stamp (M2c) | CI (`cargo test`) |
| `a_stamped_pair_that_would_cancel_keeps_a_leave` | ENTER(s1)+LEAVE(s2), in both orders of the stamps, pumps one LEAVE carrying the higher; ENTER(s1) + an unstamped LEAVE pumps a LEAVE carrying s1; ENTER(s1)+LEAVE+ENTER pumps one ENTER carrying the highest stamp; an unstamped ENTER+LEAVE pumps nothing. Shown red on the tree that cancels a stamped absent → absent entry (M2e) and on the tree that pumps a kept LEAVE followed by an ENTER as an UPDATE (M2g) | CI (`cargo test`) |
| `a_short_stream_is_not_queued_behind_a_long_one` | round-robin: one stream's single entry leaves before another's 1000-entry backlog. Shown red on the tree with one FIFO across streams | CI (`cargo test`) |
| `a_push_of_a_replaced_registration_lands_nowhere` | the stream key: a push of a replaced registration lands nowhere. Shown red on the tree that matches a push by `query_id` alone | CI (`cargo test`) |
| `a_push_into_an_idle_channel_is_sent_at_once`, `a_push_after_the_writer_drained_sends_its_own_entry`, `the_release_of_a_hold_pumps` | the pump points: on push, after the insert, and on release. Shown red on the tree whose push does not pump, on the tree whose push pumps before it inserts, and on the tree whose release does not pump | CI (`cargo test`) |
| `the_largest_stream_is_the_victim_of_an_overflow` | the bound's victim, also when held by a re-snapshot. Shown red on the tree whose victim is the pushing stream | CI (`cargo test`) |
| `a_marked_stream_drops_its_pushes_until_the_close`, `a_delivery_routed_before_the_resnapshot_cannot_follow_it` | the drop from the mark until the close. The second shown red on the tree whose drop ends at the buffer's activation | CI (`cargo test`) |
| `entries_discarded_at_the_mark_never_follow_the_resnapshot` | the entries discarded at the mark are never sent. Shown red on the tree that skips the discard | CI (`cargo test`) |
| `a_write_during_the_resnapshot_scan_is_in_it`, `a_row_moved_out_between_the_resnapshot_scan_and_its_seed_leaves` | the re-snapshot's capture. Shown red on the tree that activates the buffer after the scan, and on the tree without `mark_capturing` | CI (`cargo test`) |
| `a_delivery_parked_at_its_structure_read_loses_nothing_to_the_reset` | a delivery whose structure read precedes the capture mark and whose reverse-index read follows the reset loses nothing: its write is older than the scan's read. Not red on the tree that resets before it marks: that order loses nothing either, for the same reason | CI (`cargo test`) |
| `a_live_update_on_a_full_queue_resnapshots_the_subscriber`, `a_failed_encode_resnapshots_every_subscription_that_shares_the_value` | a full queue and a failed encode re-snapshot, with no disconnect. Shown red on the tree whose overflow disconnects, and the second on the tree whose failed encode disconnects | CI (`cargo test`) |
| `one_request_is_in_flight_per_connection`, `one_resnapshot_runs_per_connection_at_a_time` | one re-snapshot in flight per connection. Shown red on the tree that sends every request at once | CI (`cargo test`) |
| `an_in_flight_resnapshot_is_charged_until_it_is_written` | an in-flight re-snapshot counts in the stage and node bytes until it is written. Shown red on the tree that does not charge it | CI (`cargo test`) |
| `a_dropped_connection_returns_its_share_of_the_node_sums` | a connection's entries leave the node sums when its stage drops. Shown red on the tree whose stage drop returns nothing | CI (`cargo test`) |
| `the_node_budget_sheds_the_connection_with_the_most_bytes`, `pushes_that_shed_at_once_both_return` | the node budget and its lock order. Shown red on the tree without the budget, and on the tree that sheds under the pushing stage's lock | CI (`cargo test`) |
| `the_stage_series_are_registered_at_zero` | the stage's series at zero from the first scrape. Shown red on the tree that registers the age gauge lazily | CI (`cargo test`) |
| `live-event-loss`, stage arms (`tests/integration-rust`) | end to end, each write staging 400 updates and one `SERVER_EVENT`, so the stage overflows on updates long before its map events reach half a bound: a stopped reader of 400 live queries is re-snapshotted, not disconnected (no `topgun_live_event_loss_disconnects_total` increment, `topgun_live_resnapshots_total{outcome="sent"}` rises) and every view equals a fresh query, also on a chunk-capable connection with an update written after a re-snapshot was queued; a disconnect fails the arm at once with its cause | CI (`pnpm test:integration-rust`) |
| `a_held_update_is_written_after_the_last_chunk_of_its_resnapshot` (`network/handlers/websocket.rs`) | the hold until the last `CHUNK`: a re-snapshot of three `CHUNK`s with an update of its registration staged behind it and small messages that pass it; the update is written after the last `CHUNK`. Shown red on the writer that releases when it dequeues the re-snapshot and on the one that releases after its first `CHUNK` | CI (`cargo test`) |
| `a_resnapshot_close_whose_registration_is_removed_meanwhile_sends_nothing` | an unsubscribe that runs inside a re-snapshot's close leaves no stream and gets no `QUERY_RESP`. Shown red on the close that installs a missing stream | CI (`cargo test`) |
| `Q12` (`packages/client/src/__tests__/QueryManager.test.ts`) | the client: a second `QUERY_RESP` of the same wire id replaces the rows and a later update applies | CI (`pnpm test`) |
| `the_map_event_fold_keeps_the_last_put_and_the_last_remove_in_order` | the map-event fold: its eight pairs of one- and two-frame entries. Shown red on the tree that folds `REMOVE`+`PUT` into `PUT` | CI (`cargo test`) |
| `folded_map_events_leave_the_client_at_the_unfolded_record` | a proptest over LWW events with rising stamps, any interleaving of reads and any client state of the statement's scope (no record, a record below the events' stamps, or one at or above them with a value no event carries; a pending put or not): the client model of `SyncEngine.applyServerEvent` ends at the unfolded delivery's record. Shown red on the tree that folds `REMOVE`+`PUT` into `PUT`, on the tree that pumps a two-frame entry's second frame first, and on the tree that folds `PUT`+`REMOVE` into `REMOVE` (a client with a pending put keeps the `PUT`) | CI (`cargo test`) |
| `a_remove_then_put_is_pumped_remove_first` | a key's `REMOVE` and later `PUT` leave in two frames, `REMOVE` first, and a client holding a record stamped above the `PUT` ends at the `PUT`. Shown red on the tree that pumps the `PUT` first | CI (`cargo test`) |
| `map_events_alone_at_a_bound_disconnect_the_connection`, `the_victim_of_an_overflow_is_always_a_query_stream` | the bound with map events: past it with no query stream holding an entry the connection is disconnected (`stage_overflow`, counted once) and its stage drops everything; with one, the query stream is the victim and the map events stay. The first shown red on the tree that discards the map events without the owed loss | CI (`cargo test`) |
| `the_fifth_map_driven_shed_within_the_window_disconnects` | the rate limit: with map events at half a bound, four overflows re-snapshot and the fifth within 10 s disconnects (`stage_overflow`); with the four aged past the window, or with map events below half a bound, the fifth re-snapshots. Shown red on the tree without the limit | CI (`cargo test`) |
| `the_node_budget_disconnects_the_connection_with_the_most_map_bytes` | the node budget's second step: with map events only, the connection with the most staged map-event bytes is disconnected until the node is within the budget, and the other keeps its entries. Shown red on the tree without the step | CI (`cargo test`) |
| `an_or_event_goes_to_the_channel_and_an_lww_event_to_the_stage` (`service/domain/crdt.rs`) | the route: an LWW event is staged, an OR-Map event goes into the channel. Shown red on the tree that stages OR events and on the tree that sends every event to the channel | CI (`cargo test`) |
| `an_in_flight_resnapshot_alone_over_the_bound_is_waited_out` | a bound passed only with an in-flight re-snapshot's charge keeps the staged map events and the connection; staged events passing it on their own still disconnect. Shown red on the tree that drops the map events whenever no query stream is left | CI (`cargo test`) |
| `in_flight_resnapshots_over_the_node_budget_disconnect_no_one` | the node budget's second step runs only while the staged bytes alone pass the budget, and stops once they are within it. Shown red on the tree whose second step counts the in-flight charges | CI (`cargo test`) |
| `the_fifth_map_driven_node_shed_within_the_window_disconnects` | the rate limit on the node shed's first step. Shown red on the tree whose node shed does not count | CI (`cargo test`) |
| `overflows_of_the_in_flight_charge_alone_do_not_count_toward_the_rate_limit` | an overflow at the stage bound caused only by an in-flight re-snapshot re-snapshots its victim but is not counted toward the rate limit: six such overflows with map events at half a bound leave the connection connected. Shown red on the tree that counts without the staged-only guard | CI (`cargo test`) |
| `the_node_budget_sheds_nothing_for_in_flight_bytes_alone` | with the node over its budget only by in-flight re-snapshot bytes, its shed marks no stream, requests no re-snapshot and disconnects no one. Shown red on the tree whose shed loops on the budget with the in-flight bytes | CI (`cargo test`) |
| `a_cluster_peers_map_events_are_dropped_and_counted_never_lost` | a cluster peer at a bound drops its map events, counted (`peer_overflow`), never enters the lost state, and is not chosen by the second step. Shown red on the tree whose peers lose as clients do, and on the tree whose second step chooses peers | CI (`cargo test`) |
| `a_loss_with_no_connection_and_the_pushes_after_it_are_counted` | `no_owner` and `after_loss` are counted. Shown red on the trees that do not count them | CI (`cargo test`) |
| `an_empty_put_folded_into_an_entry_changes_and_counts_nothing` | a `PUT` without a record leaves the entry and the fold counter as they are. Shown red on the tree that counts it | CI (`cargo test`) |
| `client_writes_of_one_key_are_broadcast_with_rising_stamps` (`service/domain/crdt.rs`) | the stamps one key's events carry rise, also for client stamps that fall. Shown red on the tree that keeps a client's stamp | CI (`cargo test`) |
| `slow-link-overtake` H (`tests/integration-rust`) | end to end on a throttled link: a `TopGunClient` that stops reading for 40 s mid-transfer while its LWW map is written at 20/s holds its updates and map events in its stage, is not disconnected (no `topgun_live_event_loss_disconnects_total` increment of any cause, no client disconnect), and converges to a fresh query once it reads again. Asserted on Linux only | CI (`pnpm test:integration-rust:slow-link`) |

### TG-LIVE-005: The candidates of a write contain every live query it can concern

- **Scope:** the query subscriptions of one map on one node (`MapIndex`, `query/sub_index.rs`),
  and the writes `QueryRegistry::deliver_mutation` delivers to them.
- **Statement:** the candidates of a write contain every subscription of the map, registered when
  they are read, whose filter accepts the new value, whose window holds the key, or whose delta
  buffer is active. A subscription placed in `always` is a candidate of every write. At a close, the
  fold's reverse-index inserts are published before the subscription leaves the capturing list, and
  a candidate reader reads the capturing list before the reverse index. A removed subscription
  leaves no entry in any index structure.
- **How it is enforced:** a subscription is placed once, at `register`, under one conjunct every
  record its filter accepts satisfies (an `Eq`, an `In`, a range bound), or in `always` when it has
  none the index can hold. An entry of `where` is an `Eq` conjunct beside those of the predicate, its
  name a path as in the evaluator; `_key` is never one, because a write's value does not hold the key.
  A field is resolved, and a number normalized, by the evaluator's own
  functions (`predicate.rs`), and the whole filter is evaluated per candidate, so the index may say
  more than the filter and never less. The placement and the capturing list are read in one critical
  section. A window changes its keys in the reverse index under its own lock, together with its
  rows, and the key's own lane, the seed, the fold and a reset are the only ones to add a key; the
  last three end before the subscription leaves the capturing list. A removal takes the registration
  out of every list in one critical section and then detaches its window, for good.
- **Not claimed:** that a candidate is concerned (a two-sided range is listed at its lower bound;
  a filter with `Or`, `Not`, `Like`, `Neq` and the like is a candidate of every write, and so is one on
  `_key` alone, TODO-1208); that a
  delivery that read its candidates before a removal does not deliver to it; that registering and
  removing cost what they did. Measured on a Mac, three runs against the release before it:
  registering 10 000 subscriptions of distinct values took 4.8–6.2 ms against 3.3–3.5 ms, of one
  value 4.3–4.6 ms against 3.1–3.4 ms; disconnecting 10 000 connections of one subscription each, all
  of one value, 131–148 ms against 100–109 ms. A filter's attribute is copied and
  hashed under the registry's guard, so registering and removing grow with its bytes: an `in` of 128
  elements under a 1 MiB attribute, the map holding no other subscription of that field, took
  138–142 µs to register and 195–202 µs to remove, against 20–24 µs and about 1 µs.
- **Maintaining code:** `query/sub_index.rs`; `query/window.rs` (`apply_batch`, `attach`,
  `detach`, `reset`); `service/domain/predicate.rs` (`resolve_dot_path`, `as_f64`); `service/domain/query.rs` — `deliver_mutation`, the registry's `register` and removals,
  and the close in `deliver_live_snapshot`. Lock order: as `TG-FAN-001` states it.
- **Enforcing test:** `the_candidates_contain_every_subscription_a_write_concerns`
  (`sub_index.rs`); `the_reverse_index_follows_the_placed_windows`,
  `a_row_moved_out_of_the_filter_leaves`, `a_removed_subscription_leaves_no_entry`,
  `a_seeded_subscription_removed_by_identity_leaves_no_entry`,
  `a_delivery_parked_across_a_removal_inserts_nothing`,
  `a_seed_after_an_unsubscribe_inserts_nothing`,
  `a_write_during_the_scan_that_matches_nothing_leaves_the_snapshot`,
  `a_write_collected_inside_the_close_is_delivered`,
  `a_delivery_parked_between_its_reads_across_the_close_is_delivered`, `a_close_ends_the_capturing`
  (`query.rs`). Each was shown red on the trees the table names.
- **Violation consequence:** a live query misses a write for good: its client holds a row that
  left the query, or lacks one that entered it, until the key is written again; or the index keeps
  entries of subscriptions that are gone.
- **Discovered by:** TODO-931 (a write visited every live query of its map); designed and
  catalogued by SPEC-433d.
- **Status:** decided, **enforced**.

| Enforcer | What it covers | Where it runs |
|----------|----------------|---------------|
| `the_candidates_contain_every_subscription_a_write_concerns` (`sub_index.rs`, proptest, 10 000 cases) | the superset over arbitrary filters and values from a small, colliding domain, each candidate once, and no dangling entry after replacements and removals. Shown red on ten trees: an integer and its float apart; integers keyed unrounded; `where` names read literally; `_key` indexed as a field; `In` listed under its first element only; a `gte` bound treated as strict; a `value_ref` leaf listed under its `value`; an `Or` child, or a `Not` one, taken as a conjunct; a nil `where` constant placed as a miss | CI (`cargo test`) |
| `a_write_a_conjunct_excludes_has_no_candidate`, `the_placement_is_the_most_selective_conjunct` (`sub_index.rs`) | the index filters, and which conjunct it chooses | CI (`cargo test`) |
| `the_reverse_index_follows_the_placed_windows` (`query.rs`) | the reverse index is exactly the placed windows' keys. Shown red on four trees: an entered key is not inserted; the trim does not remove; a LEAVE does not remove; an emptied key stays | CI (`cargo test`) |
| `a_row_moved_out_of_the_filter_leaves` (`query.rs`) | the LEAVE of a row moved out of the filter. Shown red on the tree that does not insert an entered key | CI (`cargo test`) |
| `a_removed_subscription_leaves_no_entry` (`query.rs`) | a replacement and a disconnect. Shown red on the tree whose disconnect leaves the `Eq` entry and on the one whose `register` leaves the replaced one's | CI (`cargo test`) |
| `a_seeded_subscription_removed_by_identity_leaves_no_entry` (`query.rs`) | a subscribe that gives up after its seed. Shown red on the tree whose `remove_if_same` does not detach | CI (`cargo test`) |
| `the_placement_of_a_filter_of_many_ranges_is_chosen_in_one_pass`, `a_long_attribute_is_kept_once_for_all_elements_of_an_in` (`sub_index.rs`) | what a hostile filter costs: the choice is linear in its conjuncts and is made before the registry's guard is taken, and the index keeps a filter's text a constant number of times. Shown red on the tree that looks the field of each upper bound up in a list, and on the one that keeps the attribute per element | CI (`cargo test`) |
| `a_delivery_parked_across_a_removal_inserts_nothing`, `a_seed_after_an_unsubscribe_inserts_nothing` (`query.rs`) | a window change that runs after the removal. Both shown red on the tree whose windows do not stay detached | CI (`cargo test`) |
| `a_write_during_the_scan_that_matches_nothing_leaves_the_snapshot` (`query.rs`) | the capturing list. Shown red on the tree whose candidates leave it out | CI (`cargo test`) |
| `a_write_collected_inside_the_close_is_delivered` (`query.rs`) | the close's order. Shown red on the tree that ends the capturing before the fold | CI (`cargo test`) |
| `a_delivery_parked_between_its_reads_across_the_close_is_delivered` (`query.rs`) | the reader's order. Shown red on the tree that reads the reverse index first | CI (`cargo test`) |
| `a_close_ends_the_capturing` (`query.rs`) | the close ends the capturing, also with nothing captured. Shown red on the tree that ends it only after a fold | CI (`cargo test`) |
| `a_window_is_the_oracle_over_any_sequence` (`window.rs`, proptest, 4 000 cases) | the window's deltas, keys and ranks are those of the algorithm that sorted every row per write. Shown red on four trees: the old place searched with the new value's key; no ENTER for the row a removal lets in; an unlimited window's ranks in arbitrary order; a trimmed row kept in the membership set | CI (`cargo test`) |

### TG-LIVE-006: A QUERY_SUB holds the global worker only for its registration, its scan is bounded by its connection's lifetime and by the node's scan permits, every QUERY_SUB that fails is answered with a frame carrying its query id, and one connection's subscribes are bounded by its own slots

- **Scope:** a `QUERY_SUB` (live or one-shot) a WebSocket client sends to one node, from
  `dispatch_one_message` through the global worker to its answer; a query of a `POST /sync` request,
  which `dispatch_queries` runs as a one-shot `QUERY_SUB` (f); the order in which the global
  worker receives one connection's `QUERY_SUB`s and `QUERY_UNSUB`s, and its `SEARCH_SUB`s,
  `SEARCH_UNSUB`s, `HYBRID_SEARCH_SUB`s and `HYBRID_SEARCH_UNSUB`s; and the re-snapshots of
  `TG-LIVE-004`, which share the scan permits.
- **Statement:**
  (a) **Prefix.** On the global worker, inside the future the query service returns (never in its
  `call` before the future), a `QUERY_SUB` runs only its prefix, which awaits nothing: the checks
  (live aggregate, cursor), the lookup of its connection (none: answered `Empty`, nothing reserved
  or spawned), the admission (below), and, for a live subscribe, the **reservation** of its
  `(map, connection, query id)`. A reservation captures nothing, stages nothing and no fan-out sees
  it; it replaces a registration or a reservation of the same id on the map, and `QUERY_UNSUB` and
  the connection's removal remove it as they remove a registration. A `QUERY_SUB` that the
  authorization layer refuses, or that the operation timeout ends while the policy gate is pending,
  runs no part of the prefix.
  (b) **Task.** The rest runs in a subscribe task, bounded by its connection's lifetime and by no
  operation timeout. It first compiles the query's regular expressions one at a time and yields after
  each, so a frame full of costly ones holds neither the global worker nor a runtime thread for longer
  than one of them takes; one that does not compile ends the task as (d) says. The whole check has the
  time limit of a scan, 30 s (`QueryConfig::timeout_ms`), measured after each pattern: past it the query
  is answered as a scan is that runs into the limit, with `QUERY_FAILED` of kind `internal`, and its
  reservation, node permit and slot are released. Then a live subscribe
  takes a slot on its connection's outbound queue,
  which its snapshot is later sent through (`TG-LIVE-001`(c)); when none is free it gives its
  node permit (c) back, waits for a slot with no timeout, and then waits for a node permit again,
  so an admitted subscribe is never refused afterwards; that wait is metered by depth
  (`topgun_query_subscribe_task_waiters`) and by the age of the oldest
  (`topgun_query_subscribe_task_oldest_wait_seconds`, at most 1 s stale). Then it waits for a
  scan permit, then, for a live subscribe, turns its reservation into the capturing registration
  — the buffer switched on before `register` — only if the reservation is still its own (else it
  ends and sends nothing), and then scans, seeds, gives the permit back, fences and closes as
  `TG-LIVE-001` states. A subscribe waiting for a queue slot or a scan permit captures nothing, and
  one waiting for a queue slot holds no node permit and no scan permit. The task gives its node
  permit back before it sends a one-shot answer or a failure answer, so no subscribe task holds a
  node permit while it waits for its connection's outbound queue. The order is: queue slot, node
  permit, scan permit. The read loop of a connection cancels the connection's token when it ends,
  before it waits for its in-flight requests; a task whose token is cancelled ends and sends
  nothing.
  (c) **Bounds.** At most 256 subscribe tasks of a node hold a node permit at once; a subscribe
  that finds none free at admission is refused before anything is reserved, with the transient
  `Overloaded`. The node bound counts subscribes doing work: a subscribe waiting for its client
  holds only its own connection's slot. Subscribe and re-snapshot scans hold one of the
  node's scan permits each, `available_parallelism` clamped to 1..16: a subscribe from before its
  registration to its seed, a re-snapshot from after its frame slot to its seed; neither holds one
  across a fence, a close or a send. Waiting is a FIFO queue with no timeout, metered by
  `topgun_query_scan_waiters` and `topgun_query_scan_oldest_wait_seconds` (at most 1 s stale).
  A connection holds at most 32 subscribe slots. A `QUERY_SUB`, live or one-shot, holds one from
  before its classification until its subscribe task ends, or, when no task is admitted, until its
  dispatch returns. A `QUERY_SUB` that finds no free slot waits, with no timeout, until a slot
  frees or its connection's token is cancelled; a cancelled wait admits and sends nothing, and no
  later inner message of its envelope is dispatched. The connection's read loop reads no frame
  after one that carries a `QUERY_SUB` or a `QUERY_UNSUB` until every `QUERY_SUB` of that frame
  holds a slot and every `QUERY_SUB` and `QUERY_UNSUB` of it is in the global worker's inbox, was
  refused by it (`Overloaded`, closed), or failed its classification; a `QUERY_UNSUB` takes no slot
  and never waits for one. The global worker runs its inbox in order, one request at a time, so it
  runs one connection's `QUERY_SUB`s and `QUERY_UNSUB`s in the order the client sent them, and any
  later frame's global-worker operation after them. The read loop waits in the same way for a
  `SEARCH_SUB`, `SEARCH_UNSUB`, `HYBRID_SEARCH_SUB` and `HYBRID_SEARCH_UNSUB`, which take no slot, so
  a live search that is left in the turn it was opened in does not stay registered. Because a `QUERY_SUB` waits for a slot, a burst
  of one connection waits and is never refused by the node bound unless other connections hold more than 224
  node permits. Re-snapshots take no slot. The waiting `QUERY_SUB`s are metered node-wide, summed
  over the connections, by depth (`topgun_query_subscribe_slot_waiters`) and by the age of the
  oldest (`topgun_query_subscribe_slot_oldest_wait_seconds`, refreshed at least every second while
  one waits).
  (d) **Answer.** A `QUERY_SUB` that fails gets a frame carrying its query id: at the transport, a
  live subscribe shed or timed out before its registration gets the empty snapshot and
  `QUERY_SNAPSHOT_OVERFLOW` of `TG-LIVE-001`(c), and every other error one
  `QUERY_RESP { queryId, code: QUERY_FAILED, error }`; in the task, an error or a panic gets that
  `QUERY_FAILED`, for a live subscribe only if its registration was still its own when the
  failure removed it (the removal by buffer identity says so). The `error` text is
  `the query could not be served: {kind}`, `kind` the error kind; it never holds the error's
  message. A `QUERY_SUB` this server cannot read is answered once with `QUERY_FAILED` as well, live or
  one-shot, top-level or inside a `BATCH`: one that does not decode (`TopGunMessage`) but whose type and
  query id do, and one whose `regex` or `like` patterns are refused: one does not compile, is larger
  than its share or comes from a `valueRef`, or they are too many (`TG-PRED-001`). The text is one of two fixed ones, which say which of the two it is; nothing is
  registered — for the second a live subscribe's reservation is removed first, and if that was no longer
  its own (a `QUERY_UNSUB`, a newer subscribe of the id) nothing is sent — and it costs one operation (`TG-RATE-001`). A frame refused for its depth or as
  malformed, one before authentication and one of another type get no frame. A panic in the task is
  counted in `topgun_operation_panics_total` and logged once at
  `ERROR` without the query id (`TG-DISP-002`).
  (e) **Metrics**, registered at zero: `topgun_query_subscribe_tasks` (running subscribe tasks,
  those waiting for their client included, so it can pass 256), the two scan waiter gauges, the
  two subscribe slot gauges, the two node-permit waiter gauges of (b),
  `topgun_query_sub_failures_total{kind}` with every error kind and `unreadable_query` (every error
  answer sent).
  (f) **Over HTTP `/sync`.** Each item of `queries` that has a `queryId` that is a string gets exactly
  one item in `queryResults`, in the order asked, with the payload a `QUERY_RESP` would carry; an item
  without one is skipped. The items are decoded one by one after the body, each in the frame a socket
  would bring it in, so one that cannot be read gets the answer of (d) and harms no other, unless it is nested deeper than
  256 levels, which the decoding of the body refuses with a 400 for the whole request; `snapshotOnly`
  is taken as `true`. The queries run after the request's operations, one after the other, by (a) to (d)
  as one-shots. In the place of the connection the operation carries the sender of one answer
  (`SubscribeSlot`): the task sends its payload there, nothing is registered, and no connection or slot
  is involved. The caller has left when the receiver is gone, with a dropped request or at the deadline:
  then a task ends as at a cancelled token, its scan aborted and its permits back, and a query still in
  the worker's inbox starts none. The handler awaits the dispatch first, whose error is the answer, and
  only then the receiver; a sender that is gone without an answer is `QUERY_FAILED` of kind `internal`
  at once. The queries of one request have 20 s together from where the handler began: the one that runs
  then, and each one behind it, which is not started, gets `QUERY_FAILED` of kind `timeout`, so the
  acknowledgement of the operations is not lost to the 30 s limit of the HTTP layer. Whoever builds a
  failure counts it, once. The TypeScript client (`HttpSyncProvider`) asks a live query again with every
  poll, until it is left or the connection is lost: an error keeps the rows, the same one again is not
  reported, and the next good answer clears it.
  **Why a `Forbidden` answer adds no oracle:** `Forbidden` on a `QUERY_SUB` comes from
  `tenant_violation` (decided on the name's prefix) or from a policy evaluated with no record
  (`TG-AUTHZ-001` Stated limits), so it is independent of whether the map exists; the `error` text
  is fixed and carries no map name, tenant or text of the error. It tells the caller only that its
  own request was refused.
- **Not claimed:**
  - The place among the answers of a `QUERY_SUB` that does not decode: nothing of it reaches the global
    worker, so the read loop does not wait for it as (c) says for the others, and its `QUERY_FAILED` may
    come after the answer to a later frame.
  - That the node permits are free of costly patterns: a check holds its permit for up to 30 s and one
    pattern more, so eight connections with 32 such queries each can have every other `QUERY_SUB` of the
    node refused as `Overloaded` for that long (TODO-1203).
  - That regular expressions are cheap once a query is admitted. They are compiled again for every row:
    in the scan, on a runtime thread in batches of up to 1024 rows without a yield, so the scan's own
    limit of 30 s fires only between batches, and for every write of the map on the map's fan-out lane,
    which nothing cuts. The operation timeout reaches neither.
  - A frame of a subscription already in flight when the client sends `QUERY_UNSUB` and a
    `QUERY_SUB` reusing the id is routed to the new subscription: a wire race every frame of a
    reused id shares (the TypeScript client uses a fresh id per send).
  - A distinct, retryable answer for a transiently failed `QUERY_SUB`: `QUERY_FAILED` is terminal
    for `QueryManager` (TODO-1110).
  - A frame for the other single-message request kinds that fail (TODO-1089), except searches
    (`TG-SRCH-001`); `SEARCH_SUB`,
    `HYBRID_SEARCH_SUB` and the sync requests still run on the global worker.
  - Fairness between connections inside the admission bound and the scan-permit queue; DAG
    fragments a peer runs for a coordinator take no scan permit. A shed at the node bound is
    answered as in (d); a retryable code for it is TODO-1110.
  - Frames behind a waiting `QUERY_SUB` wait with it, heartbeats included, and so does a frame
    that carries a `QUERY_UNSUB`, though the `QUERY_UNSUB` itself takes no slot. A connection whose
    32 subscribe tasks all outlast the reaper's idle bound can be reaped.
  - After an envelope that carries a `QUERY_SUB`, a `QUERY_UNSUB` or one of the four live search
    messages of (c), the read loop also waits until every inner message before the envelope's last
    one of these has finished dispatching (envelope dispatch is sequential), for example an
    `OP_BATCH` under `per_op` fsync or a one-shot search; so an envelope whose last counted message
    is an unsubscribe makes the read loop wait for every inner message before it. Only raw clients are affected: the TypeScript SDK sends no `BATCH`.
  - A `PING` behind a waiting `QUERY_SUB` gets no `PONG` until the `QUERY_SUB` holds a slot. The
    SDK drops a socket whose heartbeat is unanswered for 15 s and resends every live query on the
    next connection, so a reconnect burst whose subscribes, all but the last 32, need more than
    15 s to be admitted can turn into a reconnect loop.
  - What the read-loop wait costs per `QUERY_SUB` or `QUERY_UNSUB` frame (one oneshot, one
    wake-up of the read loop, and the wake placed after the message's `enqueue`) is not measured:
    the load harness sends `QUERY_SUB` only at connection start and no harness arm sends
    `QUERY_UNSUB`.
  - A socket closed by the client while its read loop waits is noticed only on the next read, a
    failed write or the reaper.
  - The order among a connection's frames that carry neither a `QUERY_SUB` nor a `QUERY_UNSUB`:
    they are not waited for, and their operations run concurrently (TODO-478), those of a live search
    named in (c) excepted; nor the order of a
    `QUERY_SUB` or `QUERY_UNSUB` against partition-routed frames (`OP_BATCH`, `CLIENT_OP`), which
    other workers run and which the reservations of (a) and `TG-LIVE-001` govern.
  - A `QUERY_UNSUB`, `SEARCH_UNSUB` or `HYBRID_SEARCH_UNSUB` that is refused leaves its subscription
    live: when its `enqueue` returns
    `Overloaded` (answered with the generic 429 `ERROR`, which carries no query id) or `Internal`,
    and when the op-rate limiter drops its frame (TODO-1089, TODO-1110).
  - Room for owed events: each live subscribe of a connection, at most 32, and each running
    re-snapshot holds one reserved slot of the connection's outbound queue from its reserve to its
    close, and an owed event that finds the queue full disconnects the connection (`TG-LIVE-003`).
    A live subscribe that waited for its slot keeps it while it waits for a node permit again.
  - A subscribe slot frees only once its snapshot or answer is queued, so the read-loop wait of
    (c) depends on the client reading its socket. A client that stops reading while staying
    connected keeps its 32 slots, but no node permit.
  - A `QUERY_UNSUB` does not end a subscribe waiting for its outbound slot: that ends when a slot
    frees (then it sends nothing) or with the connection. While a `QUERY_SUB` of a connection waits
    for one of its 32 slots, the read loop reads no further frame, so a `QUERY_UNSUB` sent after
    it cannot free a held slot in-band.
  - `topgun_operations_total` and its duration histogram measure a `QUERY_SUB`'s prefix only.
  - A test of the `QUERY_FAILED(internal)` the outer subscribe task sends when a valid answer
    cannot be encoded: no reachable input makes that encode fail, so the branch is read, not shown.
- **Maintaining code:** `service/dispatch.rs` — `PartitionDispatcher::enqueue` (the synchronous
  `try_send` into the worker's inbox) and `EnqueuedOperation`;
  `network/handlers/http_sync.rs` — `dispatch_queries`, `decode_query`, `answer_query`; its client side
  `packages/client/src/connection/HttpSyncProvider.ts`;
  `service/domain/query.rs` — `subscribe_prefix`, `spawn_subscribe_task`,
  `subscribe_tail`, `acquire_scan_permit`, `QueryRegistry::reserve` / `register_reserved` /
  `unregister` / `unregister_by_connection`, the reservation and subscribe guards,
  `query_sub_failed_frame`, `unreadable_query_frame`, `Asker`, `QueryService::answer`,
  `QueryService::resnapshot` (its scan permit);
  `acquire_subscribe_slot`, `SUBSCRIBE_SLOT_WAITERS`, `SUBSCRIBE_SLOTS_PER_CONNECTION`;
  `service/operation.rs` — `SubscribeSlot`;
  `network/handlers/websocket.rs` — `dispatch_one_message` (the `QUERY_SUB` error arms, the slot
  take and release, the single `handed_on` after `enqueue`), `decode_message` (the query id of a frame
  that does not decode), `InboundFrame::query_messages` and `is_counted_query_message` (the frame
  admission), `dispatch_envelope` (the stop at a cancelled
  admission) and `handle_socket` (the cancel at read-loop exit, the subscribe-slot wait). Lock order: as `TG-FAN-001` states it.
  Citations are line-number-free.
- **Enforcing test:** `a_held_subscribe_does_not_hold_the_global_worker`,
  `a_subscribe_slower_than_the_operation_timeout_delivers_its_snapshot`,
  `a_closed_socket_ends_its_held_subscribe`,
  `a_failed_one_shot_and_live_subscribe_are_answered_query_failed`,
  `a_query_sub_the_server_cannot_read_is_answered_once_and_charged_once`,
  `what_names_no_query_gets_no_frame`,
  `an_unreadable_query_sub_over_the_budget_gets_the_back_off_alone`,
  `a_query_is_served_while_the_patterns_of_another_are_compiled`,
  `a_parked_subscribe_whose_node_permits_close_is_answered_query_failed`,
  `a_policy_refused_subscribe_registers_nothing_and_is_answered`,
  `one_connection_burst_past_the_task_bound_gets_every_snapshot`,
  `frames_behind_a_waiting_subscribe_wait_with_it`,
  `subscribes_answered_without_a_task_give_back_their_slot`,
  `a_subscribe_waiting_for_a_slot_is_dropped_when_its_connection_ends`,
  `subscribes_past_the_task_bound_are_answered_at_the_transport`,
  `a_query_unsub_in_the_next_frame_reaches_the_worker_after_its_subscribe`,
  `a_query_sub_after_an_unsub_of_the_same_id_is_not_removed_by_it`,
  `a_query_frame_wakes_the_read_loop_before_its_task_ends_and_an_unsub_takes_no_slot`,
  `live_search_frames_are_counted_and_take_no_subscribe_slot` (`websocket.rs`);
  `a_cancelled_connection_ends_its_subscribe_task`,
  `an_unsubscribe_after_a_held_subscribe_leaves_no_registration`,
  `a_refused_pattern_releases_what_the_subscribe_held`,
  `a_pattern_check_past_the_limit_of_a_scan_is_answered_and_releases`,
  `an_unsubscribe_while_waiting_for_a_permit_leaves_nothing`,
  `a_failure_after_an_unsubscribe_or_a_replacement_sends_nothing`,
  `subscribe_tasks_past_the_bound_are_refused_before_registering`,
  `a_tail_that_cannot_encode_is_answered_query_failed`,
  `a_panicking_subscribe_task_is_answered_and_counted`, `subscribe_metrics_render_from_zero`,
  `scans_wait_for_a_scan_permit_and_the_wait_is_metered`,
  `a_subscribe_waiting_for_a_permit_on_a_hot_map_does_not_overflow`,
  `a_live_subscribe_waits_for_a_full_outbound_queue`,
  `a_live_subscribe_waiting_for_its_queue_ends_with_its_connection`,
  `a_stalled_reader_holds_no_node_permit`,
  `a_one_shot_answer_parked_on_a_full_queue_holds_no_node_permit`,
  `a_one_shot_without_a_connection_is_answered_to_its_caller`,
  `a_one_shot_ends_when_its_caller_leaves`,
  `a_subscribe_with_nobody_to_send_to_is_an_error` (`query.rs`);
  `a_subscribe_slot_gives_its_one_content_to_one_taker` (`operation.rs`);
  `queries_past_the_deadline_time_out_and_the_operations_are_acknowledged`,
  `a_dropped_request_ends_its_query`, `a_query_that_loses_its_answer_fails_at_once`,
  `a_failed_scan_fails_only_its_own_query`, `a_query_without_a_free_task_is_overloaded`,
  `an_unreadable_query_is_answered_alone` (`http_sync.rs`);
  `the_global_worker_answers_after_a_panicking_subscribe` (`tests/handler_panic_integration.rs`);
  at the wire, `tests/integration-rust/query-sub-answers.test.ts`, `http-queries.test.ts` (f),
  the client's part of (f) also in `packages/client/src/__tests__/HttpSyncRecovery.test.ts` ("queries"),
  `search-values.test.ts` (a live
  search left in the turn it was opened in), `map-name-refusal.test.ts`,
  `tenant-delete.test.ts`, `policy-templating.test.ts` (default run) and cases D and E of
  `query-snapshot-overflow.test.ts` (liveness suite).
- **Violation consequence:** a heartbeat and every sync request of the node stall behind one slow
  scan; a query slower than the operation timeout can never be served; a client query waits for
  ever for an answer; a failure is routed to a newer subscription of the same id and ends it; a
  subscribe waiting for a permit overflows its buffer and goes terminal after its resubscribes;
  one client's burst of more than 256 `QUERY_SUB`s, which the SDK sends on every reconnect of a
  client with that many live queries, is partly refused: its live views go empty and resubscribe
  up to three times, and its one-shot queries fail; a live subscribe that meets its connection's
  full outbound queue is answered with `QUERY_SNAPSHOT_OVERFLOW` and resubscribes into the same
  queue, or holds a scan permit while it waits for the queue; a client that stops reading its
  socket while staying connected holds node permits for as long as it stays, and eight such
  clients refuse every other connection's subscribes; a `QUERY_UNSUB` sent right after its
  `QUERY_SUB` reaches the global worker first and leaves a subscription the client believes gone,
  fed with updates until the connection closes, and a `QUERY_SUB` sent right after a `QUERY_UNSUB`
  of the same id is removed by it.
- **Discovered by:** TODO-1102 (a reconnect scan of 2.4 s and 5.0 s on the global worker, and the
  `[empty, overflow]` loop of a scan longer than the operation timeout); TODO-1122 (the read loop
  woken before a `QUERY_SUB` was enqueued, and `QUERY_UNSUB` frames not waited for).
- **Status:** decided, **enforced**.

### TG-LIVE-008: A client connection's own LWW write is confirmed on each of its live queries of the map, or covered by a snapshot, and the TypeScript client shows the write until then

- **Scope:** one node; an LWW write a client connection sends over WebSocket with an op id — a PUT
  carrying a record or a REMOVE, applied under `StampPolicy::Mint`, so its `OP_ACK.stamps` carries
  the stamp `c` minted for it (`TG-LWW-002` 1, `TG-KEY-001`) — and the live query subscriptions of
  that same connection on the written map (`TG-LIVE-001`), delivered from the write's fan-out lane
  entry (`TG-FAN-001`). (c): a replayed own LWW op with an op id of that class (`TG-SYNC-005` (d)),
  sent over WebSocket, and the live query subscriptions of the replaying connection on the map,
  delivered from the replay's own-only lane entry. (d): the live, cursor-less queries of the
  TypeScript client over one WebSocket connection to a single server, and the LWW writes — a PUT
  with a record, or a REMOVE — that client makes through its maps while the query has a listener.
- **Statement:** (a) every live subscription `S` of the writing connection on the map, as
  registered when the write's delivery reads its candidates, is staged exactly one frame of the
  written key `k` stamped `c`, in `S`'s apply→push order (`TG-LIVE-001`(b)): either the delta of
  `k` its window apply yields, carrying `c` (an own REMOVE's deltas included, `TG-LIVE-001`(i)), or,
  when its apply yields no delta of `k` or `S` is no candidate of the write, the **confirm entry**:
  a `QUERY_UPDATE` `LEAVE` of `k` with a nil value, stamped `c` — an ordinary stamped `LEAVE`, no new
  change type and no new message type. Nothing more is sent to `S` for the write. A capturing `S`
  records the write in its buffer as any write (`TG-LIVE-001`); an `S` whose stream is marked, or
  has no installed stream, whose delta could not be encoded, or whose connection is closing or gone,
  is sent nothing, and its re-snapshot or its end covers the write. The confirm entry is folded in
  the delta stage as any stamped delta (`TG-LIVE-004`): it is never cancelled and keeps the highest
  stamp; an entry it begins, followed by an `ENTER` of `k` before the pump, is pumped as an `UPDATE`
  stamped with the highest stamp. No other connection is staged a delta beyond those it would be
  staged without this invariant: its frames are those of the write's ordinary fan-out, byte for
  byte, with one exception — confirm entries are charged to the node stage budget like any delta,
  so under budget pressure the node shed (`TG-LIVE-004`) may pick another connection for
  re-snapshot where it otherwise would not.
  (b) every live `QUERY_RESP` without `code` that a live subscribe or a re-snapshot sends as its
  snapshot — empty or not, with or without a cursor — carries `watermark`, a stamp minted from the
  node clock that mints op stamps, after the snapshot's scan and immediately before its lane fence;
  the snapshot is the query's answer (its page, for a cursored query; clamped at
  `max_query_records`, `TG-QRY-001`) over a state that holds every write whose server-minted stamp
  is below `watermark`, and no write gets the watermark itself. It also carries `ownStamps`, one
  `{key, millis, counter, nodeId}` per key, sorted by key, for each own LWW write of the connection
  its buffer captured — the highest own stamp captured for the key, not lowered by a later capture
  of the key by another writer — and omits it when there is none. The exceptions carry neither
  field and are always followed, on the same query id, by the coded `QUERY_SNAPSHOT_OVERFLOW`, on
  which the client resubscribes: the leading scan frame of a subscribe whose buffer overflowed, and
  the leading empty frame of a live subscribe answered `Overloaded` / `Timeout` (the
  `Err(e @ (OperationError::Overloaded | OperationError::Timeout { .. })) if
  live_query_id.is_some()` arm of the WebSocket handler's dispatch result match, built from
  `QueryRespPayload::default()`). Every answer that sets `code`, and every one-shot answer, carries
  neither. Every own write of the connection with ack stamp `c` that a live subscription `S` of it
  does not cover by a snapshot (`c < watermark`, or `ownStamps[key] >= c`) is confirmed after that
  snapshot by a stamped frame of `S` (clause (a)), or covered by a later `QUERY_RESP` of `S` — the
  re-snapshot of a marked stream, or the snapshot of the resubscribe after an overflow — or `S` or
  its connection ends. Frames without the two fields encode byte for byte as before them.
  (c) a replayed own LWW op with an id (`TG-SYNC-005` (d)), sent over WebSocket, is acknowledged
  with a `replayStamps` entry `r` (and no `stamps` entry); every live subscription `S` of that
  connection on the map, as registered when the own-only entry's delivery reads its candidates, is
  staged exactly one frame of the key stamped `r`, as clause (a) states at `r`; no other connection
  is staged any frame for it, and no `SERVER_EVENT` or journal record is made. Every snapshot
  minted after `r` has `watermark > r` and is over a state that holds the replayed op's applied
  copy (applied before `r` was minted), unless the server has lost that copy since it acknowledged
  it (Not claimed).
  (d) **the client half.** (1) From the synchronous step of an own LWW write on, each such query of
  the map shows the write as it evaluates it: the value projected to `fields`, when it matches the
  filter and, for a query with a `limit` and no page loaded, its place among the rows held is within
  the limit; else no row. (2) While the write is unresolved no server delivery changes the row shown
  for the key; deliveries only move the key's *stream row*, what the server's stream last said of it.
  (3) The write is resolved at the first of: a `QUERY_UPDATE` of the key stamped at least its cover
  stamp (its `OP_ACK.stamps` or `replayStamps` entry), before or after the ack that names it; a
  code-less snapshot whose `ownStamps` entry of the key is at least that stamp; one whose
  `watermark` is above it; its permanent refusal, its drop by back-pressure, or its end without an
  op in the op log (a commit the storage refused, of a PUT or a REMOVE), unless the storage never
  opened; its acceptance without a stamp; once it was accepted, the first snapshot after a
  lost connection, or the query's error, when the server does not serve the query; or together with
  a later own write of the key that is resolved in any of these ways except a refusal, a drop or a
  failed commit. No stamp of one connection is compared on the next. (4) With an unresolved write of
  the key left, the query shows the newest one, with that write's own value; with none left it shows
  the stream row, so by `TG-LIVE-001` (b) it ends on the server's row — with three exceptions, in
  which it shows the own value until the key's next delivery (a pre-load from storage is none): a
  write accepted without a stamp or on a query the server does not serve, a write that could not be
  stored because the storage never opened, which no server will hear of, and an own edit of a row loaded by `loadMore` whose confirm
  `LEAVE` is the last thing the stream said of the key (that LEAVE says that the first page, the
  server's window, does not hold the row). A page of `loadMore` gives a stream row only to a key that
  has none from the live stream: the page may have been read before it. The stamps only order: none reaches the map, storage or
  the clock (`TG-LWW-002`).
- **How it is enforced:** `apply_op_under_writer` (`crdt.rs`) gives the lane entry its confirm —
  the writing connection and `c` — exactly when the op's `ack_stamp` is `Some` and the op came over
  a connection; `deliver_mutation` (`query.rs`) stamps the written key's deltas with `c` on that
  connection's subscriptions only, and reads the writer's registrations of the map
  (`MapIndex::candidates`, the per-connection list `by_conn` of `sub_index.rs`) in the same critical
  section as the capturing, `always` and field-index lists. For a candidate `S` the confirm entry
  is appended to the one push of `S`'s apply continuation (`LiveWindow::apply_batch_then`, under
  `S`'s window lock) when the apply encoded no delta of `k`; by the window's own property — a write
  of a key the window shows before or after yields a delta of that key, and a single-key apply
  yields no delta of another key without one of it — that push then holds nothing else. For a
  writer registration that is no candidate, the confirm entry is pushed inside
  `apply_batch_then(std::iter::empty(), …)`'s continuation, which runs under `S`'s window lock as
  an apply that yields no delta does. Every push goes through `handle.stage.push`; the node shed
  runs after the section. **Why a non-candidate does not show `k`:** `S` was neither capturing nor a
  field-index hit nor in `always` when the candidates were read, and the reverse index read after
  them showed its window not tracking `k`. The candidates contain every subscription, registered
  when they are read, whose predicate accepts the new value, whose window holds the key or whose
  buffer is active (`TG-LIVE-005`), so `S` rejects the written value (or the write is a remove) and
  its window did not hold `k`. After that read only `k`'s own lane, which runs this delivery, or a
  re-snapshot's seed can add `k` to `S`'s window. A re-snapshot whose capture began before the
  candidates were read made `S` capturing, so `S` is a candidate. One whose capture began after
  scans the store after this write was applied (capture before scan, `TG-LIVE-004`), so its seed
  shows `k` only at the value of a later write of `k` that `S` accepts, whose delivery runs on
  `k`'s lane after this one and yields a delta of `k` after the confirm. The confirm push is ordered
  with such a re-snapshot twice over: it is made under `S`'s window lock, which the re-snapshot's
  reset and seed take, and inside a delivery whose lane ticket the re-snapshot's lane fence waits
  for before its close (`TG-LIVE-004`, `TG-FAN-001`); so it lands before the stream's mark
  (discarded with the stream) or between the mark and the close (dropped), never after the close.
  (b): `QueryService` holds the node clock (`bootstrap.rs` passes `wv_hlc`, the clock
  `WriteAdmission` mints op stamps with; a `SimNode` passes its write-admission clock) and mints the
  watermark at the two sites, the live subscribe tail and the re-snapshot, after the scan permit is
  dropped and before `fence_lanes`. The clock is one mutex-guarded monotone clock, so a stamp below
  the watermark was minted before it; a client op is admitted to its lane before its stamp is minted,
  with no await between (`TG-FAN-001`), so it holds a ticket taken before the fence call, and the
  fence delivers it before the close — captured if delivered while the buffer was active, else
  applied before the scan read its key; a write not enqueued saw no subscription after its apply, so
  the scan ran after it (`TG-LIVE-001`). `deliver_mutation` passes the delivery's confirm stamp to
  `DeltaBuffer::route` for the writer's own subscriptions, the buffer keeps the highest per key
  under the lock that `activate` and the close also take, and the close puts them into the
  snapshot. A marked writer stream: every push or confirm `DeltaStage::push` drops was decided
  before the re-snapshot began capturing — `route` found the buffer inactive under that lock before
  `activate`, or, for a non-candidate, its candidates were read before `mark_capturing`, after which
  every write of the map is a candidate — and `activate` and `mark_capturing` precede the scan, which
  precedes the mint, so the re-snapshot's `watermark > c`. A re-snapshot that overflows sends one
  coded frame and removes the registration, and the resubscribe's watermark is minted later; one
  abandoned for a replaced registration is covered by the replacing subscribe's later watermark; a
  failed one disconnects. The subscribe overflow branch sends its leading frame with both fields
  cleared; `QueryRespPayload::default()` leaves both `None` and both are skipped when `None`.
  (c): the replay branch of `apply_op_under_writer` (`cover_replay`), under the key's writer and
  after the check that found the mark (set after the earlier copy's apply) or the floor (raised
  only after the client received the earlier copy's ack, sent after its apply), reads the stored
  record (`RecordStore::get` without touch; a failed read refuses the op with `Internal` before
  anything is taken), admits a lane ticket, mints `r` from the node clock with no await between,
  and enqueues an own-only entry through `enqueue_own_confirm` with the key's current record and
  the confirm `(connection, r)`. `deliver` makes no `broadcast_server_event` call for it and calls
  `deliver_own_confirm`, the body of `deliver_mutation` with `own_only`: every candidate not of the
  confirm's connection is skipped before its `route`, so the connection's candidates are applied,
  stamped and captured as in (a)/(b) at `r` (the window apply of the current record re-yields only
  what the window shows, since every earlier write of the key was delivered before it on the lane),
  and `confirm_non_candidates` stages the confirm entry in its non-candidates. The replay branch
  calls no `record_journal`. `r` comes from the clock that mints watermarks after the earlier
  copy's apply, so a watermark above `r` was minted after it; an earlier copy applied before a
  restart that the store or the WAL still held at the start is in the store before the node listens,
  so before `r` and every later watermark. One found by its mark after a restart is such a copy (the
  mark is rebuilt from its WAL frame, `TG-WAL-016`); one found by a re-reported floor may have been
  lost.
  (d): `SyncEngine.recordOperation` gives the write to the queries (`QueryManager.ownWriteMade`)
  before its first `await`, binds the op id in the step that pushes the op (`ownWriteLogged`), before
  it can be sent, and reports a write that ends without that push (`ownWriteFailed`) from its
  `finally`, or once it is known whether the storage opened, when its commit was refused
  (`ownWriteUnsent` if it never did). `applyOpAck` reports every `stamps` and `replayStamps` entry before any acceptance and
  before the return of an ack that matches no sent batch, and takes the accepted ids from the ack
  (its `results`, else the sent batch it names), not from the op log, which a load can have emptied;
  with a provider that has `sendBatch` (cluster mode) it reports no stamp. The manager forgets an id
  at its first answer. In `QueryHandle` an overlay per key holds the unresolved writes, the stream
  row and the highest stamp seen since it opened, and one step (`resolve`) after every event drops
  each passed write with those made before it, since a key's stamps follow the server's apply order
  (`TG-KEY-001`). `onConnectionLost` clears the handles' `watermark` and the overlays' seen stamps and
  turns every stamp cover into "the next snapshot"; the last listener's leaving discards all of them.
- **Not claimed:**
  - Cluster: an op sent on another connection, or applied on another node, than the query's gets
    no confirm (TODO-276/277/471/494/850); the confirm target is a connection id of the applying
    node.
  - HTTP `/sync` writers (no connection: their remove deltas stay unstamped everywhere), verbatim
    (trusted-origin) writes, id-less client removes, and OR ops (`OR_ADD` / `OR_REMOVE`, and mixed
    LWW/OR keys; TODO-993): no confirm and no stamp on their `LEAVE`.
  - `SERVER_EVENT` REMOVE stamps (TODO-918) and remove stamps on other connections' streams.
  - Cross-key order (`TG-FAN-001`).
  - Shed selection under node budget pressure (above). Confirm bytes are delta bytes with no bound
    of their own: a bulk writer of `N` distinct keys with `M` live queries its writes leave
    unchanged stages up to `N·M` entries; coalescing beyond one entry per key per stream (a
    per-subscription "passed up to stamp" marker) is TODO-1137.
  - Current-client edge cases: after `QueryHandle.resetChangeTracker()` the all-as-add emission
    comes at a confirm instead of at the next real change.
  - (b) in a cluster: a snapshot covers the writes the node holding the subscription applied.
    Writes with a verbatim stamp: (b) is about server-minted stamps, and no production LWW PUT is
    verbatim today.
  - (b) on a snapshot clamped at `max_query_records` (`has_more: true`): its rows are the clamped
    answer, so a write below `watermark` of a key past the clamp is covered as a non-row of that
    answer, which is what the same query without the write answers too (`TG-QRY-001`).
  - (d) for cursor and live-search queries and one-shot reads (an own write shows at its
    frame), and for OR entries, which no live query shows (TODO-993).
  - (d), that the row is the server's while a write is accepted without a stamp — by a server without
    `OP_ACK.stamps`, in cluster mode: another client's change applied after the
    write but delivered before its ack, or a snapshot scanned before the write, is not corrected until
    the key's next change or the next snapshot; the same for a query the server does not serve, beside
    its error. Over HTTP `/sync`, whose acks carry no stamp, the next snapshot is the next answered
    poll (`TG-LIVE-006` (f)).
  - (d), that the last of several own writes of one key is the row the query ends on where the server
    applies an earlier one after it: a second copy it does not recognise, a cluster, or another tab
    (`TG-SYNC-004` (f), Not claimed). The query ends on what the server applied last.
  - (d), a page of `loadMore` read before an own write of a key it holds and received after that write
    was resolved: the page's older row shows, as any loaded row is not live.
  - (d), a write the server acknowledged and lost (`TG-SYNC-005`, TODO-653): the query ends on the
    server's rows, without it, while the map and storage still hold it.
  - (d), a refused write in the map: the query drops it, the map and storage keep it (TODO-919), so
    the pre-load of a query subscribed later shows it until the server answers.
  - (d), a newest write that `drop-oldest` drops, or that a second copy's refusal ends, after the
    server applied it: the row goes back and returns at its frame; a loaded row does not return.
  - (d), a bound on how long a write is shown that is never answered (refused transiently again and
    again, or not sent because the storage never answers the read of the stored ops,
    `TG-SYNC-004` (f)): other clients' changes of the key stay hidden as long.
  - (d) for a write in flight when the query is opened, or made while the query had no listener
    (TODO-1147): a snapshot scanned before the write shows the old row until its frame.
  - (d), the rows a limited query holds beyond the server's: a write that leaves the window offline
    leaves it one row short, also when an own write that sorted past the limit would now fit; one that sorts last among the rows held is shown until its `LEAVE`
    (TODO-1005).
  - (d), a loaded row whose own edit brought it onto the first page and which another client removed
    or moved off before the frame was sent arrives as one `LEAVE` at the write's stamp, which the
    client cannot tell from the confirm: it keeps the row until a snapshot. A replayed own edit of a
    loaded row, or one merged with a later stamped change, makes an existing row leave.
  - (d), an emission while storage neither answers nor fails: a query's first emission waits for its
    pre-load, though its synchronous rows (`getSnapshot()`) hold the write.
  - (c), that a snapshot after `r` holds the applied copy when the server lost that copy after it
    acknowledged it — in the `batched` fsync window at a power loss, or through a restored backup, a
    rollback or a wiped data directory — and a floor the client reports again covers it: the op is
    answered as a replay with `r`, and the frame at `r` and every later snapshot say what the store
    holds, which is without the copy (`TG-SYNC-005`, Not claimed; TODO-653).
  - (c), that a resend always gets further than the one before: a replay takes a place in its key's
    lane, where a skipped op took none before, so any refusal of the lane (`TG-FAN-001`) — the key at
    1024 pending entries, other writers' of the key included, or the lane at its entries or bytes
    bound, which entries of other keys and maps fill too — also refuses a replay with `Overloaded`.
    While the lane stays at a bound, a resent sub-batch of any size can be refused at its replays
    again and again, before it reaches its new operations (read from the code, not measured).
  - (c) for a replay over HTTP `/sync`, of an OR op, of an id-less op, or one that reaches another
    node; a replay refused with a transient error is confirmed only once its resend is answered.
- **Maintaining code:** `service/domain/crdt.rs` — `apply_op_under_writer`, `ack_stamp`;
  `service/domain/fanout_lane.rs` — `LaneEntry`'s confirm; `service/domain/query.rs` —
  `QueryRegistry::enqueue_fanout`, `deliver_mutation`, `confirm_non_candidates`;
  `query/sub_index.rs` — `MapIndex::candidates`, `Structure.by_conn`; `network/delta_stage.rs` (the
  fold, unchanged); `network/connection.rs` (`encode_query_update`, unchanged). (b):
  `service/domain/query.rs` — `QueryService::with_node_hlc`, `mint_watermark`, the live subscribe tail,
  `resnapshot`, `deliver_live_snapshot`; `query/delta_buffer.rs` — `route`, `Captured::Entries`;
  `core-rust/src/messages/query.rs` — `QueryRespPayload.watermark`, `own_stamps`, `KeyStamp`;
  `bootstrap.rs` — `build_services`; `sim/cluster.rs` — `SimNode::build`. (c):
  `service/domain/crdt.rs` — the replay branch of `apply_op_under_writer` (`cover_replay`),
  `WriterOutcome`, `AckStamps`; `service/domain/fanout_lane.rs` — `LaneEntry`'s own-only flag,
  `deliver`; `service/domain/query.rs` — `enqueue_own_confirm`, `deliver_own_confirm` (the own-only
  branch of `deliver_mutation`'s body); `network/handlers/websocket.rs` — `ack_stamps` and the
  `OP_ACK` fold; `service/operation.rs` — `OpOutcome.replay_stamps`; `core-rust/src/messages/sync.rs`
  — `OpAckPayload.replay_stamps`. (d): `packages/client/src/QueryHandle.ts` — `showOwnWrite`,
  `coverOwnWrite`, `dropOwnWrite`, `resolve`, `isPassed`, `isLoadedRowConfirm`, `ownRow`, `sources`,
  `onResult`, `onUpdate`, `mergePageResults`, `setServerError`, `onConnectionLost`;
  `packages/client/src/sync/QueryManager.ts` — the `ownWrite*` calls, `onConnectionLost`, `runLocalQuery`;
  `packages/client/src/SyncEngine.ts` — `recordOperation`, `applyOpAck`, `handleOpRejected`, the
  back-pressure drop, `handleConnectionLost`, `resetConnection`; `packages/core/src/schemas` — `stamp`,
  `watermark`, `ownStamps`, `replayStamps`. Citations are line-number-free.
- **Enforcing test:** `the_lane_carries_the_confirm_of_a_stamped_client_write` (`crdt.rs`),
  `the_written_keys_deltas_carry_the_write_stamp`,
  `each_live_query_of_the_writer_gets_one_frame_of_its_write`,
  `an_own_remove_of_a_key_the_query_does_not_show_is_confirmed`,
  `a_write_of_a_shown_key_yields_a_delta_of_it`,
  `a_confirm_cannot_be_pushed_after_a_promotion_that_followed_it`,
  `a_non_candidate_confirm_is_ordered_with_a_reseed`,
  `a_confirm_entry_folds_as_a_stamped_leave`, `an_own_or_op_confirms_nothing` (`query.rs`);
  `sim_each_live_query_of_a_writer_receives_its_own_writes_stamp_under_a_partition`
  (`tests/sim_own_confirm.rs`). (b): `tg_live_008_query_service_mints_from_the_write_admission_clock`
  (`bootstrap.rs`); `tg_live_008_a_subscribe_watermark_is_minted_before_its_fence`,
  `tg_live_008_a_resnapshot_watermark_is_minted_before_its_fence`,
  `tg_live_008_an_empty_live_snapshot_carries_a_watermark`,
  `tg_live_008_a_cursored_live_snapshot_carries_a_watermark`,
  `tg_live_008_a_one_shot_answer_carries_no_watermark`,
  `tg_live_008_every_non_success_live_answer_sets_code_and_no_watermark`,
  `tg_live_008_a_subscribe_overflow_pair_leads_without_a_watermark`,
  `tg_live_008_an_own_write_captured_above_the_watermark_is_in_own_stamps`,
  `tg_live_008_a_writer_stream_marked_by_a_failed_encode_is_covered_by_its_resnapshot`,
  `tg_live_008_a_writer_stream_marked_by_a_stage_overflow_is_covered_by_its_resnapshot`,
  `tg_live_008_a_marked_writer_stream_whose_resnapshot_overflows_is_covered_by_the_resubscribe`
  (`query.rs`); `a_key_keeps_the_highest_own_stamp_routed_while_active` (`delta_buffer.rs`);
  `query_resp_without_the_new_fields_is_byte_identical_to_the_older_encoding`,
  `query_resp_payload_default_has_no_watermark_and_no_own_stamps` (`core-rust`);
  `sim_a_writer_subscribing_during_its_own_writes_ends_each_by_a_frame_or_its_snapshot`,
  `sim_a_marked_writer_stream_ends_each_own_op_by_a_frame_or_its_resnapshot`
  (`tests/sim_own_confirm.rs`). (c): `tg_live_008_a_replay_over_a_connection_is_confirmed_at_its_cover_stamp`,
  `tg_live_008_an_overtaken_put_replay_carries_the_newer_value`,
  `tg_live_008_a_remove_replay_of_an_absent_key_is_a_stamped_leave`,
  `tg_live_008_a_put_replay_of_a_removed_key_is_a_stamped_leave`,
  `tg_live_008_an_overtaken_remove_replay_carries_the_newer_value`,
  `tg_live_008_a_replay_is_neither_broadcast_nor_journaled`,
  `tg_live_008_a_snapshot_after_a_cover_stamp_holds_the_replayed_op` (`crdt.rs`);
  `tg_live_008_an_own_confirm_entry_visits_only_its_connection` (`query.rs`);
  `tg_live_008_a_replay_ack_carries_replay_stamps_through_the_fold` (`websocket.rs`);
  `sim_a_replayed_op_is_confirmed_at_its_cover_stamp_under_a_partition` (`tests/sim_own_confirm.rs`).
  Against a running server: `tests/integration-rust/own-write-confirm.test.ts`.
  The client's compatibility: `packages/client/src/__tests__/QueryManager.confirmCompat.test.ts`.
  (d): `packages/client/src/__tests__/QueryHandle.ownWrites.test.ts` (the rules of one query),
  `packages/client/src/__tests__/QueryHandle.ownWrites.model.test.ts` (random schedules against a model
  of the server),
  `packages/client/src/__tests__/TopGunClient.ownWrites.test.ts` (the engine's reports),
  `packages/client/src/__tests__/QueryHandle.burst.test.ts` (its cost),
  `packages/react/src/__tests__/useQuery.ownWrites.test.tsx`, and against a running server
  `tests/integration-rust/own-write-live-query.test.ts` and `clock-skew.test.ts` S5.
  Each was shown red on the mutant the table below names.
- **Violation consequence:** a client that waits for its own write to come back on each of its
  live queries — to end a latency-compensated overlay at the server's order — waits for ever on a
  query the write did not change, or ends it at a frame that does not follow the write, so the
  overlay hides a later server change or shows a stale one; or another connection is sent a frame
  (a stamped remove, a confirm) it was not sent before.
- **Discovered by:** latency compensation over a server-ordered stream needs a per-stream
  acknowledgement of each own write; specified and catalogued by SPEC-452c (part 1, live confirm;
  part 2, SPEC-452c2, clause (b): the snapshot watermark and own stamps; part 3, SPEC-452c3, clause
  (c): the replay cover stamp); clause (d), the client, by SPEC-452b.
- **Status:** decided, **enforced**.

| Enforcer | What it covers | Where it runs |
|----------|----------------|---------------|
| `the_lane_carries_the_confirm_of_a_stamped_client_write` (`crdt.rs`) | the confirm's classification: a client PUT's lane entry carries its connection and the record's timestamp, a REMOVE with an id its connection and the minted stamp; an id-less REMOVE, an OR op, a PUT without a record, an expiry remove, a verbatim write and an HTTP `/sync` write carry none. Shown red on the tree that sets the confirm for OR ops (M1a) and on the one that sets it regardless of the ack stamp (M1b, the id-less REMOVE) | CI (`cargo test`) |
| `the_written_keys_deltas_carry_the_write_stamp` (`query.rs`) | (a), an own REMOVE: its LEAVE is stamped `c` on the writer and unstamped, byte for byte, on an observer, whose lagging unstamped promotion ENTER followed by that LEAVE is still cancelled, as `TG-LIVE-001` lists it. Shown red on the tree that takes the remove's stamp from the record (M2a) and on the one that sends it to every subscriber (M2b) | CI (`cargo test`) |
| `each_live_query_of_the_writer_gets_one_frame_of_its_write` (`query.rs`) | (a): the writer's three queries — one that shows `k`, one in a field index that is asserted not to be a candidate, one whose limited window keeps `k` past its limit — get the stamped UPDATE alone (still showing `k`), and one confirm LEAVE stamped `c` each; the observer's identical queries get what they got before. Shown red on the trees that send no confirm when the rows are unchanged (M3a), send a confirm to every candidate (M3b, the observer's past-the-limit query), confirm only candidates (M3c, the field-index query) and append the confirm even after a delta of `k` (M3d′, the UPDATE folds into a LEAVE) | CI (`cargo test`) |
| `an_own_remove_of_a_key_the_query_does_not_show_is_confirmed` (`query.rs`) | (a), removes: a lone own REMOVE of a key the query does not show is confirmed with a stamped LEAVE; an own PUT then REMOVE in a lagging stage fold to one LEAVE with the higher stamp. Shown red on M3a | CI (`cargo test`) |
| `a_write_of_a_shown_key_yields_a_delta_of_it` (`query.rs`, proptest) | the window property the candidate path relies on: over random limited and unlimited windows and writes, an equal-value rewrite of a shown key included, a write of a key the window shows before or after yields a delta of it. Shown red on a window mutant whose `(true, true)` arm yields nothing for an equal value (M3e) | CI (`cargo test`) |
| `a_confirm_cannot_be_pushed_after_a_promotion_that_followed_it` (`query.rs`) | (a)'s order, a candidate: the writer's own write of a key past a limited window's limit is parked in its apply continuation while another lane removes a shown key, promoting it; no frame arrives while it is parked, and the confirm comes before the promotion's ENTER, so the client model equals a fresh query. Shown red on the tree that pushes the confirm after the continuation, outside the window lock (M3f) | CI (`cargo test`) |
| `a_non_candidate_confirm_is_ordered_with_a_reseed` (`query.rs`) | (a)'s order, a non-candidate, the window-lock half only (the lane ticket is taken out by a direct `deliver_mutation`): a confirm parked under the window lock holds back a re-snapshot, so the client ends at the reseeded rows. Shown red on the tree that pushes it after `apply_batch_then` returns (M3g) | CI (`cargo test`) |
| `a_confirm_entry_folds_as_a_stamped_leave` (`query.rs`) | the fold of confirm entries from own writes: a lone confirm pumps as a LEAVE stamped `c`; a confirm then an ENTER before the pump as an UPDATE with the highest stamp; after a stamped ENTER+LEAVE it keeps the highest stamp; none is cancelled; it is charged exactly what an unstamped LEAVE of the key is. Shown red on the tree that builds the confirm without its stamp (M4) | CI (`cargo test`) |
| `an_own_or_op_confirms_nothing` (`query.rs`) | Not claimed, OR ops: an own `OR_ADD` / `OR_REMOVE` with an id yields no confirm entry and no stamp on its LEAVE. Shown red on M1a | CI (`cargo test`) |
| `sim_each_live_query_of_a_writer_receives_its_own_writes_stamp_under_a_partition` (`tests/sim_own_confirm.rs`) | (a) under a fault: on node 0 of three, nodes 1–2 partitioned, lanes parked while the writer and another writer write and remove the same keys at once; for every own op of `k` with ack stamp `c`, the writer's field-index query no write matches and its limited query each received a frame of `k` stamped at least `c`, with no re-snapshot. Shown red on M3c | CI (`pnpm test:sim`) |
| `own-write-confirm` (`tests/integration-rust`) | (a) on the wire, release binary, raw frames: the three queries of `each_live_query_of_the_writer_gets_one_frame_of_its_write`; an own REMOVE stamped on the writer's queries and unstamped, byte for byte, on the observer's; an HTTP `/sync` REMOVE confirms nothing, also to a WebSocket connection of its principal; (b) a live snapshot of an empty map and of a filter matching nothing carries `watermark`, and 24 subscribes racing the writer's own writes and two other writers' end every own write at a stamped frame or a covering snapshot, on a row at least as new as the write. Shown red on M2a, M2b, M3a–M3c and M3d′ built into the binary, on the tree that finds the confirm target by principal (M9), on the binary built before the snapshot watermark, and, in one of five runs, on M5a; M6a is not caught on the wire (no snapshot captured an own write above its watermark in the runs measured) and is caught by `tg_live_008_an_own_write_captured_above_the_watermark_is_in_own_stamps` and the sim; (c) a client that replays an applied PUT on a new connection gets `replayStamps` `r` and no `stamps`, its query that shows the key the stamped UPDATE and its query no row matches the confirm LEAVE, each once and stamped `r`, while an observer whose query shows the key gets no frame. Shown red on M7b, M7i, M7j and M7k built into the binary | CI (`pnpm test:integration-rust`) |
| `QueryManager.confirmCompat` (`packages/client`) | compatibility: on the current client, with the change tracker not reset, a confirm LEAVE of a key a handle does not hold and a confirm folded to an UPDATE of a deep-equal value change no row and emit nothing, and the shared schema parses a confirm frame and an own stamped REMOVE frame; (b) a snapshot with `watermark` and `ownStamps` gives the rows, change events and listener calls of the same snapshot without them, and the schema parses it. Shown red with the confirm frame typed as a new change type (M10), with the schema made strict and with a client that drops the rows `ownStamps` names; (c) an `OP_ACK` with `replayStamps` settles the LWW map as the same one without it, and the schema parses it. Shown red with a client that adopts `replayStamps` as record stamps and with the `OP_ACK` schema made strict. The schemas keep `stamp`, `watermark`, `ownStamps` and `replayStamps`: shown red with `replayStamps` left out of the schema (M21) | CI (`pnpm test`) |
| `QueryHandle.ownWrites`, "what a write shows" (`packages/client`) | (d)(1), the evaluation: a limited window takes a write only at a place inside it, the key's own old row not counted; own rows, pre-loaded rows and local one-shot rows hold only the `fields` asked for; an object changed in place and written again makes a change. Shown red with the limit rule left out (M2), without the projection of the local query (M3) and with a row that keeps the caller's object (M4) | CI (`pnpm test`) |
| `QueryHandle.ownWrites`, "the frame that passes a write" | (d)(2), (3): older frames never show in any emission or change event; the frame at exactly the stamp resolves the write; a frame, a merged `LEAVE` or a confirm `LEAVE` that beats the ack is remembered and the ack resolves the write. Shown red on the trees where a delivery changes the shown row (M7) and where a stamp seen before the ack is not kept (M8) | CI (`pnpm test`) |
| `QueryHandle.ownWrites`, "the snapshot that passes a write" | (d)(3), the bounds: `ownStamps` at the stamp, `watermark` above it and not at it, a snapshot scanned before the write, an answer without `watermark`, an overflow that will be resubscribed, a limited answer that covers the write and lacks the key. Shown red on the trees where any snapshot passes a write (M9a) and where `ownStamps` is not read (M9b) | CI (`pnpm test`) |
| `QueryHandle.ownWrites`, "several own writes of one key" | (d)(3), (4): the `LEAVE` of an earlier write never takes out the row a later one put back; a passed write takes the unanswered ones before it; the server applying two of them in the other order shows the last applied. Shown red on the tree where a passed write closes the overlay under a newer one (M11) | CI (`pnpm test`) |
| `QueryHandle.ownWrites.model` (`packages/client`) | (d)(2)-(4) over 8 000 seeded random schedules of a filtered query with two keys: own and foreign writes, any apply order, merged and overtaking frames, acks apart from frames, refusals, replays, resubscribes, `ownStamps` and `watermark`, lost connections with the clock set back, a pre-load. After every step the row is the newest own write's that was not refused or a later one of the server's log; at the end the rows are the server's, and no write or op id is held. No `limit`, no `loadMore`. A failure prints its seed and steps. Shown red on M11, M7, M8, M9a and on the seen stamp kept across a lost connection (Mloss-seen) | CI (`pnpm test`) |
| `QueryHandle.ownWrites`, "an own edit of a loaded row" | (d)(4), the second exception and its limits. Shown red without it (M18a) and with the looser test "no stream row, and the highest stamp seen is the write's" (M18b), which brings back a row another client removed | CI (`pnpm test`) |
| `QueryHandle.ownWrites`, "a page that arrives late" | (d)(4): a page read before the live stream gave a key's row replaces it neither when it is shown nor below an own write, and does not make it a loaded row; a loaded row that was removed is no loaded row when its key is written again. Shown red with a page that always gives its row (M-page) and with a source kept after its row (M-source) | CI (`pnpm test`) |
| `QueryHandle.ownWrites`, "the pre-load from storage" | (d)(1), (4) beside stored rows: the first emission holds the stored rows and the own write; a failed pre-load ends the wait; stored rows replace no row the server gave, and undo no own write accepted without a stamp or on a refused query while storage was read, a `REMOVE` included; a second listener waits for the first list too. Shown red with the guard "the query holds no row" (M19a), a first emission that does not wait (M19b), a failed pre-load that does not end the wait (M19c), each half of the guard left out (M19d, M19e), own values not told apart from stored ones (M-own), the mark of an own `REMOVE` dropped while storage is read (M-own-remove), and a second listener called at once (M-listener) | CI (`pnpm test`) |
| `QueryHandle.ownWrites`, "a query the server does not serve", "a lost connection", "events that must not resolve or replace" | (d)(3): the query's error resolves every answered write and holds none after it, an overflow with a resubscribe left does not; a lost connection; the last listener's leaving; a loaded page under an overlay; a second stamp; a refusal after an acceptance. Shown red with a coded answer that changes no overlay (M25, and each half, M25b, M25c), with the cover, the `watermark` or the seen stamp kept across the loss (Mloss-cover, Mloss-watermark, Mloss-seen), with the `watermark` or the overlays kept after the last listener (M26a, M26a-overlays), with a page that changes the shown row (M26b) and with a later stamp that wins (M26c) | CI (`pnpm test`) |
| `QueryHandle.burst` "5b. own writes in one turn …" | (d)(1), the cost: 5 000 own writes in one turn on a sorted query of 10 000 rows make one emission, at a live update's bound of comparator calls each. Shown red with a write that flushes at once (M17) | CI (`pnpm test`) |
| `TopGunClient.ownWrites`, "what a write shows", "which queries a write reaches" | (d)(1) through the public client and the real engine: a client that never connected shows each write in its own step, before the commit; every live query of the map by its own rules, no cursor or one-shot query, no OR write; a filter that throws fails neither the write nor another query. Shown red with the feed left out (M1) or after the first `await` (M1b), a row that keeps the caller's object (M4), only the first query fed (M5), OR writes (M5-or), cursor queries (M5-cursor) or one-shot queries (M5-one-shot) fed, and an unguarded feed (M6) | CI (`pnpm test`) |
| `TopGunClient.ownWrites`, "a write that is refused" | (d)(3), (4): the only write, the newest over an older one in flight (its own value, not the map's) or passed, an older one; a `drop-oldest` drop, a throwing back-pressure, a failed commit; transient refusals change nothing. Shown red with a rollback to the map's value (M12a), with the refusal (M12b), the drop (M12b-drop) or the write that never reached the op log (M12b-never-logged) not reported, and with a transient refusal that removes the write (M16) | CI (`pnpm test`) |
| `TopGunClient.ownWrites`, "a write the server had already applied" | (d)(3) for a replay, and the map's record keeps its own stamp. Shown red with `replayStamps` not read (M13a) and read as `stamps` (M13b) | CI (`pnpm test`) |
| `TopGunClient.ownWrites`, "a write accepted with no stamp" | (d)(4), the first exception: an older server's ack, cluster mode, a write made while the stored ops are read, which is shown at once and sent once after them. Shown red ending on the stream row (M14a) and with stamps used as covers in cluster mode (M14b). Two earlier mutants, the accepted ids taken from the op log and stamps read after the batch match, needed an op that was sent and then erased from memory by the load; since `TG-SYNC-004` (f) no frame a server sends tells them from the code | CI (`pnpm test`) |
| `TopGunClient.ownWrites`, "a lost connection" | (d)(3): the next snapshot resolves an accepted write whatever its stamps and no unanswered one; no `watermark` or seen stamp of the old connection passes a write of the new one, also after `resetConnection()`. Shown red with the cover kept (M15a), the `watermark` or the seen stamp kept (M15b), the loss not reported by the engine (M15c) and `resetConnection()` not reporting it (M15d) | CI (`pnpm test`) |
| `clientOpen` (`packages/adapters`), "what is written is shown and refused, and said once"; `storageOpen` (`packages/client`), "a commit …: the row leaves the query, and it is an ERROR" | (d)(3), (4), the storage that never opened: over the real `IDBAdapter` a PUT stays and a REMOVE stays away, queued behind the open or made after it failed; a commit refused by a storage that is open, or still opens, takes the row out. Shown red with the decision taken in the step of the rejection (M3d) | CI (`pnpm test`) |
| `useQuery.ownWrites` (`packages/react`) | (d)(1): a component re-renders with its client's own `set` and `remove`, never connected. Shown red on M1 | CI (`pnpm test`) |
| `own-write-live-query` (`tests/integration-rust`) | (d) against the release binary, over every emission and change event: a limited window entered, re-sorted and left, equal to a fresh `queryOnce` after each; a write a policy denies; writes made offline, through the reconnect; twenty rounds of five writes of one key, each made at the ack of the one before, and ten turns of five writes made at once, which end on the server's row whichever write it applied last; five connections cut right after a write was sent. Shown red on M1 (window, offline and more), M12b (the denied write) and M7 (the rounds) | CI (`pnpm test:integration-rust`) |
| `tg_live_008_query_service_mints_from_the_write_admission_clock` (`bootstrap.rs`) | (b), the clock: `build_services` records the clocks it wires; the `QueryService` clock is `Arc::ptr_eq` to the `WriteAdmission` clock and not to the `OperationService` clock. Shown red on the tree that gives `QueryService` the `OperationService` clock (M5d) | CI (`cargo test`) |
| `tg_live_008_a_subscribe_watermark_is_minted_before_its_fence`, `tg_live_008_a_resnapshot_watermark_is_minted_before_its_fence` (`query.rs`) | (b), the two mint-before-fence sites: the watermark is above every stamp the scan read and below every write admitted after the fence began, and every write below it is in the snapshot (a write parked between apply and enqueue included). Shown red on the trees that mint after the fence (M5a, at either site) and from the wall clock (M5b) | CI (`cargo test`) |
| `tg_live_008_an_empty_live_snapshot_carries_a_watermark`, `tg_live_008_a_cursored_live_snapshot_carries_a_watermark`, `tg_live_008_a_one_shot_answer_carries_no_watermark`, `tg_live_008_every_non_success_live_answer_sets_code_and_no_watermark`, `tg_live_008_a_subscribe_overflow_pair_leads_without_a_watermark` (`query.rs`); `query_resp_payload_default_has_no_watermark_and_no_own_stamps` (`core-rust`) | (b), which answers carry the fields: an empty map and a filter matching nothing, a cursored page; not a one-shot answer, nor any coded live answer (failed, overflow of a subscribe and of a re-snapshot, live aggregate refusal), nor the leading frame of a subscribe overflow pair, nor the default payload the shed pair is built from. Shown red on M5c, M5e, M5f, M5g, M5h and M5i | CI (`cargo test`) |
| `tg_live_008_an_own_write_captured_above_the_watermark_is_in_own_stamps` (`query.rs`), `a_key_keeps_the_highest_own_stamp_routed_while_active` (`delta_buffer.rs`) | (b), `ownStamps`: an own write captured above the watermark is named with its stamp; a later foreign capture of the key keeps it; a foreign capture is not named; an own write after the close gets its stamped frame. Shown red on the trees that record no own stamp at `route` (M6a) and let a later arrival replace it (M6b) | CI (`cargo test`) |
| `tg_live_008_a_writer_stream_marked_by_a_failed_encode_is_covered_by_its_resnapshot`, `tg_live_008_a_writer_stream_marked_by_a_stage_overflow_is_covered_by_its_resnapshot`, `tg_live_008_a_marked_writer_stream_whose_resnapshot_overflows_is_covered_by_the_resubscribe` (`query.rs`) | (b), the marked stream: an own write delivered after the mark and before the re-snapshot's `activate` has its push dropped and the re-snapshot's `watermark > c`; a re-snapshot that overflows answers one coded frame without the fields and the resubscribe covers the write. Shown red on the trees with no watermark on the re-snapshot (M6c) and with the re-snapshot's watermark minted before its `activate` (M6d); M5a at the re-snapshot site is caught by `tg_live_008_a_resnapshot_watermark_is_minted_before_its_fence`, not here | CI (`cargo test`) |
| `query_resp_without_the_new_fields_is_byte_identical_to_the_older_encoding` (`core-rust`) | (b), compatibility: a live snapshot with its optional fields and a coded overflow encode byte for byte as frames encoded before the fields existed, and those frames decode with both fields `None`. Shown red on the tree that writes an absent `watermark` as nil (M10b) | CI (`cargo test`) |
| `sim_a_writer_subscribing_during_its_own_writes_ends_each_by_a_frame_or_its_snapshot`, `sim_a_marked_writer_stream_ends_each_own_op_by_a_frame_or_its_resnapshot` (`tests/sim_own_confirm.rs`) | (b) under a fault: on node 0 of three, nodes 1–2 partitioned, lanes parked; a writer subscribes while its own and another writer's writes are applied, made after its fence began and made racing its close; and a writer's stream is marked by a stage overflow during its own writes and re-snapshotted. Every own op ends at a stamped frame or a snapshot covering it, on a row at least as new as the op, some by the re-snapshot alone. Shown red on M6a, M5a and M6c | CI (`pnpm test:sim`) |
| `tg_live_008_a_replay_over_a_connection_is_confirmed_at_its_cover_stamp` (`crdt.rs`) | (c): a replay on a new connection is acknowledged with one `replayStamps` entry `r`, above the stored stamp, and no `stamps` entry; its live query gets exactly one frame of the key stamped `r` — the UPDATE where it shows the key, the confirm LEAVE where it does not; an observer's identical query gets nothing and the stored record is unchanged. Shown red on the trees that put the cover stamp into `stamps` (M7a), visit every connection's candidates (M7b, the shown arm), acknowledge `r` without enqueuing the entry (M7j) and stamp the frame with the stored record's stamp (M7k) | CI (`cargo test`) |
| `tg_live_008_an_overtaken_put_replay_carries_the_newer_value`, `tg_live_008_an_overtaken_remove_replay_carries_the_newer_value`, `tg_live_008_a_remove_replay_of_an_absent_key_is_a_stamped_leave`, `tg_live_008_a_put_replay_of_a_removed_key_is_a_stamped_leave` (`crdt.rs`) | (c), the key's current record: a put, and a remove, replayed after another writer's newer put gives one UPDATE with the newer value stamped `r`, and a remove, and a put, replayed while its key is absent one nil LEAVE stamped `r`; `r` is above the stored record's stamp, and the record, or its absence, is unchanged. The first two and the last were shown red on the tree that builds the frame from the replayed op instead of the stored record (M7l), the last alone on the tree that falls back to the op's own record when none is stored (M7n), the last two on the tree that enqueues no entry for an absent record (M7m) | CI (`cargo test`) |
| `tg_live_008_a_replay_is_neither_broadcast_nor_journaled` (`crdt.rs`) | (c): a replay sends no `SERVER_EVENT` to a subscriber of the map and adds no journal record. Shown red on the trees whose lane ignores the own-only flag for the broadcast (M7g) and that journal the replay (M7h) | CI (`cargo test`) |
| `tg_live_008_an_own_confirm_entry_visits_only_its_connection` (`query.rs`) | (c), the delivery alone: an own-only entry stages one UPDATE stamped `r` on the replaying connection's query and nothing on an observer's identical one. Shown red on M7b | CI (`cargo test`) |
| `tg_live_008_a_snapshot_after_a_cover_stamp_holds_the_replayed_op` (`crdt.rs`) | (c), the snapshot sentence: a replay parked before the key's writer while a subscribe mints its watermark and the earlier copy is applied; every snapshot whose watermark is above `r` holds the op's value, and a subscribe after the ack has a watermark above `r`. Shown red on the tree that mints `r` before the writer is acquired (M7c) | CI (`cargo test`) |
| `tg_live_008_a_replay_ack_carries_replay_stamps_through_the_fold` (`websocket.rs`) | (c), the acknowledgement: `r` is in `replayStamps`, not in `stamps`, of the aggregated WebSocket `OP_ACK` and of the partial one sent beside a permanent refusal. Shown red on the tree whose fold forwards `stamps` only (M7i) and on M7a | CI (`cargo test`) |
| `sim_a_replayed_op_is_confirmed_at_its_cover_stamp_under_a_partition` (`tests/sim_own_confirm.rs`) | (c) under a fault: on node 0 of three, nodes 1–2 partitioned, a writer's connection drops after another writer wrote the same keys, half of them always after it, and its client replays its writes on a new connection with the lanes parked; each replay ends at a frame of its key stamped at least `r`, and exactly one frame is stamped `r` itself: an UPDATE with the row stored before the replays on a query that shows the key, a LEAVE on one no row matches; the replays change no row. Shown red on M7j, M7k and M7l | CI (`pnpm test:sim`) |

### TG-SRCH-001: A search result holds the record a query returns, and every search the server reads is answered

- **Scope:** `SEARCH` and `SEARCH_SUB` with their answers and updates, on one node; for the answer
  to a failure also `HYBRID_SEARCH` and `HYBRID_SEARCH_SUB`.
- **Statement:**
  (a) **The record.** The `value` of a result of a one-shot search, of the first answer of a live
  one, and of an ENTER or UPDATE is the stored record, converted as a query converts it
  (`value_to_rmpv`); the key is beside it, not in it. A first answer takes it from the point read
  that decides whether the hit is visible, an update from the write that caused it, without a read.
  For a key of an OR-Map, which has several values and is no row of a query, `value` is nil, and so
  it is in a LEAVE. An update of an LWW key never carries nil unless the record itself is `null`.
  A write of a matching record sends its new record, also when neither score nor terms changed: an
  ENTER if the key was not among the rows, else an UPDATE. Writes of one key that fall into one
  batch, or that are made while the subscribe runs, may arrive as one update with the last record.
  The record is encoded once for each write, and its bytes go into the frame of every live search it
  is sent to.
  (b) **`limit`.** 10 if none is given; `0` gives an empty first answer; more than 10 000 counts as
  10 000, the number a query stops at (`TG-QRY-001`).
  (c) **An answer to every search.** A `SEARCH`, `SEARCH_SUB`, `HYBRID_SEARCH` or `HYBRID_SEARCH_SUB`
  that fails after it was read (refused, overloaded, timed out, panicked) gets exactly one
  `SEARCH_RESP` or `HYBRID_SEARCH_RESP` with `error` and no results under its request or
  subscription id. So does one that is well formed but does not decode, top-level or inside a
  `BATCH`, for the cost of one operation. The text is fixed, `the search could not be served:
  {kind}` or `the search could not be read by this server`: it holds no map name, tenant, policy id or
  text of an error, so a refusal reads the same for a map that exists and one that does not. For
  an overloaded search it replaces the generic 429.
  A search is authorized as a query is, `(Read, map)` with no record (`TG-AUTHZ-001`), so it hands
  out no record a query of the same caller would not.
  (d) **`loading` of the live hooks.** `useSearch` and `useHybridSearchSubscribe` say `loading: true`
  exactly while the text after the debounce is not empty (and the hook is `enabled`) and the server's
  answer to this text and these options is due: until an answer, also an empty one or an error, and only
  in the connection states `CONNECTING`, `AUTHENTICATING`, `SYNCING` and `CONNECTED`. Once `false` it
  stays `false` until the text or the options change, also over a reconnect; so it is `false`
  throughout for a text that came while there was no connection. New credentials on an open
  connection to a single server take the state to `CONNECTING` in the same step, so a login does not
  end `loading`. A client without a server is `INITIAL`: nobody is asked, and it is `false`. No render shows the rows of another
  text, and an empty text gives no rows and no error.
- **Stated limits:**
  - a frame that is malformed or too deep gets no answer, and one over the op budget gets a 429 that
    names no request: its caller waits until its own timeout or the end of the connection, and a live
    hook is `loading` until then;
  - the `limit` holds for the first answer: later matches enter without a window, also with `limit: 0`;
  - the outbound queue counts frames, not bytes: a client that does not read can hold a full queue of
    updates with their records, as with `HYBRID_SEARCH_UPDATE`;
  - a live search is authorized when it is made, as a live query is;
  - in every answer and update the record may be newer than the score and the terms beside it, and
    may then no longer hold the searched text. A live search corrects itself with the next batch
    (`TG-LIVE-002`); a one-shot answer does not;
  - the fixed text of (c) is that of the answers the transport gives. An error the search service
    itself answers keeps its own text (`store scan failed`); those of a hybrid search are in
    `TG-SRCH-002`;
  - an envelope with too many messages gets a 413 that names no request: its searches get no answer.
- **Maintaining code:** `service/domain/search/mod.rs` — `SearchService::visible_entries`,
  `WrittenValue`, `encode_search_update`, `notify_key`, `TantivyMapIndex::search` (`MAX_SEARCH_RESULTS`);
  `network/handlers/websocket.rs` — `SearchId`, `Unreadable`, `decode_message`, the search arm of
  `dispatch_one_message`; for (d) `packages/react/src/hooks/internal/useLiveSearch.ts` and
  `getSnapshotMeta` of `SearchHandle` and `HybridSearchHandle` in `packages/client/src`.
- **Enforcing test:** `search_answers_and_updates_hold_the_last_written_record`,
  `live_search_captured_remove_leaves_whatever_the_index_says`,
  `queued_events_older_than_a_skipped_write_change_nothing`,
  `a_captured_write_the_snapshot_holds_is_not_applied_at_the_close`,
  `the_spliced_search_update_equals_the_named_encoding`,
  `a_write_is_encoded_once_for_all_live_searches`,
  `tantivy_index_search_with_limit_zero_is_empty` (`search/mod.rs`);
  `a_failed_search_is_answered_once_under_its_own_id`,
  `a_search_the_server_cannot_read_is_answered_once_and_charged_once` (`websocket.rs`); at the wire,
  `tests/integration-rust/search-values.test.ts` and case C of
  `tests/integration-rust/large-response.test.ts`; the example of the search guide, which
  `pnpm test:docs` runs; for (d), `packages/react/src/hooks/__tests__/useLiveSearch.test.tsx`, and for
  the states it names `packages/client/src/__tests__/connectionState.test.ts`.
- **Violation consequence:** an app reads `result.value.title` and throws; a list shows an old
  record; a refused search leaves its caller waiting for 30 s, a live one for ever; a search field
  shows a spinner that never ends, or "nothing found" before the answer.
- **Discovered by:** TODO-1217 (every result without its record); TODO-1220; TODO-1218.
- **Status:** decided, **enforced**.

### TG-SRCH-002: Every result of a hybrid search matches its predicate and `k` counts them; it works on every map, says why it cannot be served, and embeds its text once

- **Scope:** `HYBRID_SEARCH` and `HYBRID_SEARCH_SUB` with their answers and updates, on one node.
- **Statement:**
  (a) **No index is needed.** A map that was given no index is searched as any other by `exact` and
  `fullText`, once, in the first answer of a live search and in every notifier pass. Only `semantic`
  needs one, a vector index.
  (b) **An error in fixed words.** A search that cannot be served is answered with one of these
  texts and no results, and an error of one method is that of the search, also beside others:
  - `the search text is too long` and the errors of a predicate's patterns (`TG-SRCH-003` (a),
    `TG-PRED-001` (e)), the latter whatever the methods;
  - `no search method given`;
  - `exact search needs a predicate`: `exact` is the only method and there is none;
  - `a live hybrid search returns at most 200 results`: a live one with a larger `k`;
  - `semantic search needs a vector index on this map`;
  - `no embedding provider configured for semantic search`: neither a provider nor a `queryVector`;
  - the two errors of a vector (`TG-SRCH-003` (b)), the caller's or the provider's;
  - `the embedding provider failed`: it answered with an error, or not within 4 s;
  - `store scan failed`;
  - `the search could not be served: internal`: the search of the vector index panicked;
  - `query_vector length is not a multiple of 4` and `hybrid search engine not configured`, which no
    client of ours can cause.
  They are checked in this order but for the last line, and all that can be known without the
  provider before it is asked, so it is not asked in vain. What caused an error, such as the answer
  of a provider, stays in the error and goes to the log with the name of the map: at `WARN` for a
  search that is answered, in the one `ERROR` line of `TG-SRCH-003` (c) for a pass. No frame holds it.
  (c) **One embedding for one live search.** The text of a `HYBRID_SEARCH_SUB` with `semantic` and
  without a `queryVector` is embedded once, before the subscription is registered. The vector
  belongs to that subscription and ends with it, and is never looked up by its text. The index is taken
  again after the registration, so one that was made again meanwhile is the one that is read. No pass asks the
  provider, so writes cost nothing there and a provider that fails later takes no row away.
  (d) **A failed subscribe leaves nothing.** Every way out of a `HYBRID_SEARCH_SUB` with an error, also
  by the limit of its operation, leaves no live search with its id on that connection, neither its own
  nor an older one.
  (e) **The predicate restricts every result,** whatever the methods, once, in the first answer of a live
  search and in every pass. A search reads the record of a key once. That one read decides whether a
  reader may see it (`TG-TTL-001`) and whether it matches, and gives the `value`, so a write between the
  ranking and the read cannot bring in a record that breaks the predicate. `exact` gives every record
  that matches, also one without the text, and they rank equal. The key of an OR-Map holds several
  values and no record: with a predicate it is no result, without one it is, without a `value`. `_key`
  in the predicate is a field like any other. A record on which a pattern is not matched
  (`TG-PRED-001` (e)) is no result, also under `not`. With `includeValue: false` a
  search keeps no record it has judged; those that several searches of a pass share stay until the
  pass ends (g).
  (f) **`k` counts results.** `fullText` and `semantic` each give the fusion their best `k` hits that are
  results, and ranks are counted among those; the fused list is walked until `k` are found. So a hit
  that is expired, deleted, unreadable or does not match takes no place, and there are `min(k, matches)`
  results if no part has more than 10,000 hits. An index is asked for `k` hits at first, `4k` with a
  predicate. If too few of them are results it is asked again: the text index, which gives all it has,
  for 10,000 at once, so a text is ranked twice at the most; a vector index, which leaves out removed
  keys after it has cut its list, for four times as many each time, until 10,000 or all its entries,
  those of removed keys included. The text index is made ready once for a search, and all rounds use
  one vector index. The walk lets others run every 10 ms and every 256 reads.
  (g) **A pass sends what changed.** A row is sent only if its score, its `methodScores` or its value is
  another than was sent before. Up to 50 changes of a live search in one pass, `LEAVE`s included, go one
  by one; of more, the `LEAVE`s and then one `HYBRID_SEARCH_RESP` with all rows. With at most 200 rows
  that is at most 201 frames for one pass, and the queue of a connection has room for 256. The answer
  that ends an error (`TG-SRCH-003` (c)) is the same one and is sent once if both cases meet. No later
  message overtakes such an answer, nor the first one, because their type is encoded so that the writer
  keeps them in order (`TG-WS-004` (a)): a client would undo the updates that came before an older
  answer. A pass adds an answer to those that wait for a connection only if they take at most 16 MiB
  together with it, or if none waits; else it is an owed loss, which ends the connection (`TG-LIVE-003`).
  The first answers that a handler queued count too, until they are written, but are never refused for
  their size. A pass that finds its search left or replaced under its id sends it nothing, also if
  that happened while its answer was encoded. If a pass serves more than one live search they share one time
  for "now" and the records of up to 10,000 keys and 64 MiB, which each judges by its own predicate; what
  does not fit is read again. Those with the same text and number asked for share one ranking. The pass
  lets others run between two of them.
- **Stated limits:**
  - at most 10,000 hits of each part are looked at in a round, so a condition that almost no hit meets
    can give fewer than `k`, without a sign; a `k` above 10,000 counts as 10,000. A map that is written
    between two rounds can have other hits in the second, so a search can read more than 10,000 records;
  - `semantic` finds what the recall of its index gives;
  - the depth of the fusion is `k`: a record that a part ranks behind its best `k` gets nothing from it;
  - the score of a text moves with every write to the map, so a live search with `fullText` often sends all
    its rows, or the one answer;
  - several live searches with many rows, or one over several passes, can fill the queue of a connection or
    its 16 MiB, and a slow reader then loses the connection (`TG-LIVE-003`). One that is slower than the
    writes to its map may be disconnected again after each reconnect;
  - a fast connection can lose it too, and again at every write: a pass queues its answers faster than a
    link takes them, so the answers of one pass to one connection count together. Nine live searches of one map
    with 200 rows of 10 KB each need 18 MB when all their rows change;
  - on a connection that lets small messages pass (`TG-WS-004`), acknowledgements and updates wait behind
    a large answer to a live hybrid search;
  - whether a search was left or replaced is checked right before a pass sends to it, without a lock, so a
    subscribe that ends in the time of that sending can still get rows of the older search. It needs a
    client that uses an id again; ours take a new one for each subscribe;
  - a round of the vector index that has started runs to its end, also after the 5 s of its operation or
    evaluation, while the next search is served. It matters for an index so large that a round takes
    seconds;
  - while a search waits for its provider, up to 4 s, the other searches of the node wait too
    (TODO-1029);
  - an operation has 5 s in all. If the provider answers after 3.9 s, the rest has 1 s, and such a search
    can still end with the text of the timeout;
  - `exact` beside other methods and without a predicate adds nothing, without an error;
  - a `HYBRID_SEARCH_SUB` that is refused before it reaches the search service, or that cannot be read,
    leaves an older one with its id as it is;
  - the cause in the log is cut at 1,000 characters. It does not name the searched text, but a provider
    may repeat it in its answer;
  - a hit whose record cannot be read is left out, with a `WARN`: one bad record does not fail a search;
  - a map with several vector indexes is searched in any one of them.
- **Maintaining code:** `service/domain/search/hybrid.rs` — `HybridSearchError`,
  `HybridSearchEngine::prepare` / `check` / `embed` / `search_parts` / `rank` / `rank_text` / `nearest`,
  `Walk`, `Shared`, `fits`; `search/mod.rs` — `index_registry`, `hybrid_answer`, `for_log`,
  `RegistrationGuard`, `handle_hybrid_search_subscribe`, `notify_hybrid_subscriptions_for_map`,
  `evaluate_hybrid_subscription`, `send_answer`,
  `encode_answer`, `counted`, `WaitingAnswer`, `TantivyMapIndex::rank`; `search/registry.rs` — `is_registered`.
- **Enforcing test:** `a_hit_that_is_no_result_takes_no_place`, `a_hybrid_search_reads_each_key_once`,
  `a_record_changed_after_the_ranking_is_judged_as_it_is_read`,
  `a_key_of_an_or_map_is_a_result_without_a_predicate_only`, `a_text_is_ranked_twice_at_the_most`,
  `a_search_looks_at_no_more_than_its_bound`, `a_semantic_search_goes_past_removed_keys`,
  `the_rounds_of_a_search_share_one_population`, `a_pass_reads_and_ranks_once_for_all_its_searches`,
  `a_pass_sends_the_changed_rows_or_one_whole_answer`, `no_update_passes_the_whole_answer_of_a_pass`,
  `the_first_answer_is_in_the_queue_before_a_pass_sends_one`, `a_subscribe_with_a_full_queue_returns_its_answer`,
  `a_first_answer_is_queued_whatever_waits_before_it`, `an_answer_to_a_search_that_was_left_ends_no_connection`,
  `the_whole_answers_that_wait_for_a_connection_are_bounded`, `what_the_searches_of_a_pass_share_is_bounded`,
  `a_search_without_values_holds_no_record`, `a_pass_sends_a_replaced_live_search_nothing`,
  `a_subscribe_reads_the_vector_index_that_is_there_after_its_embedding`,
  `a_map_without_an_index_registry_is_searched_as_any_other`,
  `a_search_that_cannot_be_served_is_refused_before_the_provider_is_asked` (`search/hybrid.rs`),
  `an_embedding_provider_that_fails_is_named_without_its_answer` (`search/hybrid.rs`),
  `a_failed_scan_in_a_pass_logs_its_cause_and_tells_no_client`,
  `a_panic_in_the_search_of_a_vector_index_is_an_error_of_that_search`,
  `a_failed_subscribe_ends_the_older_live_search_with_its_id` (`search/mod.rs`); at the wire,
  `tests/integration-rust/hybrid-search.test.ts` and `mcp-server.test.ts`.
- **Violation consequence:** a search for what is in stock shows what is not; a live search with many
  rows loses its connection at every write; a search on an ordinary map fails or stays empty without a word; a client
  reads an address or a key of the operator; every write to a map costs a paid call for each open
  live search.
- **Discovered by:** TODO-1218, TODO-1219, TODO-1230, TODO-1232, TODO-1053.
- **Status:** decided, **enforced**.

### TG-SRCH-003: One search costs a bounded amount for the records it reads, and a search that fails ends its own turn only

- **Scope:** the text of `SEARCH`, `SEARCH_SUB`, `HYBRID_SEARCH` and `HYBRID_SEARCH_SUB`, the query
  vector of the two hybrid ones and of `VECTOR_SEARCH`, the time of a scan, the passes of a live hybrid search, the
  allocations of a `VECTOR_SEARCH`, and what the full-text indexes hold, on one node.
- **Statement:**
  (a) **The text.** A text of more than 4,096 bytes is answered with `the search text is too long`
  and registers nothing; a hybrid search without `fullText` only embeds its text and takes any
  length. A text goes to the query parser only if it holds none of `( ) [ ] { } < > : ^ ~ * + \ ' ’`
  or a backtick, no word `NOT`, and at most 16 words, counted by the tokenizer of the index. So the
  parser never calls itself, and `"a phrase"`, `-word`, `AND` and `OR` keep their meaning. Any other
  text, and one the parser cannot read, is searched as its words: the terms the tokenizer of the
  index makes of it, each once, the first 64 at most, joined by "or"; they are the `matchedTerms`. A
  text that the parser can read and that only leaves out finds nothing, without an error. Ranking the records and scoring one
  document for a live search read a text through the same function, so a live search and its first
  answer mean the same.
  (b) **The vector.** A query vector, the caller's or the embedding provider's, that has not the
  length of the map's vector index, or holds a value that is `NaN` or infinite, is an error of that
  search, a `VECTOR_SEARCH` too. It is checked on the index handle that is searched, in every search and every pass,
  because an index can be made again with another length while a live search runs.
  (c) **A live hybrid search that fails.** In a notifier pass the shared scan of `exact` and the
  evaluation of each subscription end on their own, also by a panic. A predicate that has used 1 s of
  the shared scan is left out of the rest of it, and an evaluation that takes more than 5 s ends. A
  subscription whose part failed or took too long gets no change in that pass and keeps its rows, the
  others and the other maps are served, and one line at `ERROR` names the map until the subscription
  succeeds again. Its client is told once, by a `HYBRID_SEARCH_RESP` with its id and the error `the live
  search could not be brought up to date`. The first evaluation that succeeds again sends its changes as
  always, each `LEAVE` included, and then a `HYBRID_SEARCH_RESP` with all rows, also when none changed:
  the handle of 3.0 takes it as a new answer, which ends the error, and that of 2.2, which removes no row
  for an answer, has the `LEAVE`s before it. How many changes go one by one is in `TG-SRCH-002` (g). Both frames are owed (`TG-LIVE-003`): where the queue is full the
  connection ends. The searches of a map share one scan while their patterns
  take less than 4 MiB compiled; beyond that the others wait for the next one (`TG-PRED-001` (e)). A scan ends
  early once every predicate in it is out of time. A list of the shared
  scan is found by its subscription, never by its place among those that are left.
  (d) **A client's number sizes no allocation.** A `VECTOR_SEARCH` reserves room for the candidates
  it has, whatever its `k`.
  (e) **An index holds threads only while it is written.** A writer lives for one batch or one
  population. It has three threads at most: one that indexes, one that merges, one that commits. It
  ends only after the merges it has started, because a merge that is cut short is not made up for
  and the segments would grow without end. A batch writes under the `indexes` write lock and at most
  four populations run at a time, the others wait in the order they came, so a node has at most five
  writers. What is written under that lock merges only segments of at most 600 records, four or more of about one
  size (all below 50 records count as one), so a segment that has grown is not written again for every few
  small ones. When batches
  have added more than 100 segments to an index since it was last filled, the map is read into a new
  one behind its searches. This **refill** is a population that no search waits for: the old index
  answers until the swap, and the map stays as populated as it is. The refill counts among the four, and
  there is one at a time on the node, so searches keep three places.
  There is one population of a map at a time, but one that a search needs takes the place of a running
  refill, which then swaps nothing. A refill that fails is tried again only after 100 more segments.
  The writes made during any population go into the new index before the lock is taken while there are
  more than 600 of them, for eight rounds at most, and the rest at the swap.
  (f) **A batch that cannot be written is not lost.** When no writer can be made or a write to the
  index fails, also by a panic, the batch notifies nobody, its events stay before those of the next
  one, and that one runs a second later. A newer event of a key takes the place of the older one. So
  a live search gets these writes later, a `LEAVE` too, and `TG-LIVE-002` holds. Each partition of a
  map has its own batches: for each partition with writes to a map that has a live search, one line at
  `ERROR` names the map until a batch of that partition succeeds again, and there is one try a second.
  With 10,000 events held the task takes no more from its queue. An event that then finds the queue
  full is dropped and marks the map as needing a population, so the next one-shot search reads it from
  the store. A failed merge after the commit is only logged. A population that fails is an error for the
  searches that wait for it.
  (g) **A searched name leaves nothing behind.** A map whose scan gave no record, and that was not
  written since the start, gets no index. When its population ends, its entries in the population
  states and the write generations go. The generation goes only at 0 and when nobody else holds it: a
  new one is then the same, while an observer would go on raising a counter that nobody reads
  (`TG-LIVE-002`).
- **Stated limits:**
  - the cost grows with the records, their length and the words of the text, as in every full-text
    search, and nothing ends a search that is computing. Measured on 200,021 records, 21 of them of
    1 MB, no text took a second (`every_search_text_takes_less_than_a_second`);
  - one worker serves every search and hybrid search of a node, so each waits for the ones before
    it; the number of live searches of one connection is not limited (TODO-1114);
  - a phrase and `-word` lose their meaning in a text that is searched as its words, without a sign
    to the caller. So `-zebra -`, which the parser cannot read, finds the records with `zebra`;
  - a scan gives way between two records, so one record can still hold its thread for as long as
    `TG-PRED-001` lets it cost, about 0.3 s for each predicate, and a pass serves the live searches of a
    node one after the other: a map with many costly ones holds up those of the other maps for a second
    each;
  - the 5 s of an evaluation do not end its `fullText` part, which does not give way; (a) bounds it;
  - a row whose read from the store fails is missing from that pass of a live hybrid search, and from the answer
    that ends an error, until the next pass;
  - a live hybrid search that could not be brought up to date is tried again at the next write to its map and
    not before, so on a map that is not written it stays behind, with its error;
  - where the queue of a connection is full, the first answer of a live hybrid search is not queued by its
    handler but returned, so that a subscribe neither waits nor ends the connection. An answer of a pass can
    then come before it, and the older one replaces its rows until the next whole answer or subscribe;
  - the memory of an index is that of its records, and nothing limits the sum over the maps. An index
    that was made stays until the restart;
  - a map that was written since the start keeps an empty index when it has no record, and each name
    that ever had a live search keeps one entry in the registry's `subscriptions` and `coverage`. None
    holds a thread;
  - while four large maps are read into their indexes, the first search of another map waits and can
    end with the 5 s of its operation. The population goes on, and a later search finds the index;
  - a batch holds the lock every search of the node waits for, so a merge makes them wait. Measured on a Mac
    (`a_batch_holds_the_lock_for_a_short_time`) with 1,000,000 records of 1 KB: at most 0.11 s for
    batches of 1 or 100 records. The policy counts records and not bytes: with records of 100 KB it
    was at most 0.43 s, with records of 1 MB 0.9 s;
  - on a map that grows or whose records are rewritten at random (`a_batch_is_short_on_a_map_that_grows_or_is_rewritten`,
    a Mac, records of 1 KB) batches of 100 took 18 to 25 ms in the mean and at most 0.14 s, batches of one record
    2.3 to 5.6 ms in the mean and at most 0.11 s, up to 402,000 records and without a refill;
  - each batch opens every segment of the index under the lock. Measured on a busy Mac (load 9 to 14),
    the median batch of one record took 3 to 6 ms with 100 segments, 6 to 12 ms with 300 and 18 to
    41 ms with 1,000. Segments of more than 600 records are not merged by batches, so new
    records add about one for each 1,600 in batches of 100, one for each 600 at the worst, rewrites of records of
    a large map too, and the refill bounds their number at about 100 more than a filling
    leaves (`a_batch_stays_short_while_a_watched_map_grows`: 280,000 records written live, batches of one
    record at 1.8 to 2.0 ms in the median and 15 ms at most, never more than 139 segments);
  - a refill reads the whole map, so a map that grows by some 160,000 records under an open live search, 60,000 at the worst, or
    has as many of its records rewritten, is read once more. One whose place a population has taken
    reads on to the end of its scan and holds its place that long. A refill starts in the task that serves the live hybrid searches, so a long pass there
    delays it. While it runs, both indexes are in memory;
  - a panic while the live searches of a map are told of a batch is caught and logged at `ERROR`. The
    batch is written and not told again, so all live searches of the map, of every client, may miss its
    changes from there on, a `LEAVE` or a clear too: a row then stays in the view until its key is
    written again or the search is opened again. No such panic is known;
  - the server sets no panic hook, so Rust prints every caught panic to stderr too, each time and at
    its full length, beside the one line in the log;
  - while an index is filled, up to 10,000 texts may wait in memory for the one thread that indexes,
    in each of the four populations. By reading, not measured;
  - while an index cannot be written, a one-shot search of a watched map does not find the writes that
    wait, unless the map is populated again. A write that would fail for ever holds up the live searches of its map and partition; none
    is known;
  - the list of signs is that of `tantivy-query-grammar` 0.25. A new version of `tantivy` needs a
    look at its grammar.
- **Maintaining code:** `service/domain/search/mod.rs` — `TantivyMapIndex::text_query`,
  `holds_operator`, `hybrid_text_too_long`, `attempt`, `notify_hybrid_subscriptions_for_map`, `exact_lists`,
  `evaluate_hybrid_subscription`, `send_answer`,
  `TantivyMapIndex::write`, `write_to_index`, `run_batch_processor`, `process_batch`,
  `SearchMutationObserver::mark_needs_population`, `Populations::refill` / `start` / `run`,
  `PopGuard::settle`;
  `search/hybrid.rs` — `HybridSearchEngine::check`, `fits`, `exact_matches`, `Walk`; `service/domain/query.rs` — `handle_vector_search`;
  `dag/processors.rs` — `FilterProcessor`; `TURN` in `service/domain/predicate.rs`.
- **Enforcing test:** `a_search_text_is_read_as_documented_or_as_its_words`,
  `a_live_search_out_of_time_is_told_once_and_then_gets_all_rows`,
  `a_scan_ends_when_every_predicate_is_out_of_time` (`search/hybrid.rs`),
  `an_evaluation_that_takes_too_long_ends_its_own_turn`,
  `live_searches_with_large_patterns_share_several_scans`,
  `a_live_search_whose_queue_is_full_is_not_left_untold`, `a_costly_exact_search_gives_way`,
  `a_costly_filter_of_a_vector_search_gives_way` (`query.rs`),
  `a_costly_filter_ends_its_turn_after_a_record` (`dag/processors.rs`),
  `a_panic_ends_the_turn_of_one_live_hybrid_search`,
  `a_panic_in_the_shared_scan_ends_the_turn_of_the_exact_searches`,
  `a_thousand_batches_leave_few_segments_and_every_record`, `a_batch_merges_segments_of_one_size`,
  `a_batch_that_fails_is_tried_again_and_loses_nothing`,
  `a_merge_that_fails_leaves_the_batch_written`,
  `a_failing_batch_takes_no_more_than_its_bound_from_the_queue`,
  `a_failed_batch_is_tried_once_more_at_a_shutdown`,
  `a_live_search_converges_whatever_fails_between`, `at_most_four_populations_run_at_a_time`,
  `a_search_of_a_name_without_a_record_leaves_nothing`,
  `a_search_of_an_empty_map_keeps_the_counter_its_writes_raise`,
  `a_write_during_the_population_of_an_empty_map_is_found`,
  `an_index_of_too_many_segments_is_filled_again_behind_its_searches`,
  `a_failed_refill_is_not_started_again_by_each_batch`,
  `a_population_takes_the_place_of_a_running_refill`,
  `a_displaced_refill_takes_no_writes_from_the_population`,
  `refills_leave_three_places_to_searches`,
  `many_writes_during_a_scan_are_added_before_the_swap`,
  `a_search_finds_what_a_full_queue_refused`,
  `a_panic_in_a_notification_does_not_end_the_batches_of_the_map` (`search/mod.rs`);
  `a_vector_search_with_a_value_that_is_not_finite_is_an_error` (`query.rs`);
  `a_query_vector_that_does_not_fit_the_index_is_an_error` (`search/hybrid.rs`); by hand, because
  they need a release build, `every_search_text_takes_less_than_a_second`,
  `a_batch_holds_the_lock_for_a_short_time` and
  `a_batch_stays_short_while_a_watched_map_grows` (`search/mod.rs`) and
  `count_alloc_vector_search_reserves_for_its_candidates` (`query.rs`); at the wire,
  `tests/integration-rust/search-limits.test.ts`.
- **Violation consequence:** one search stops the node, or holds up every other client's searches;
  live hybrid searches stand still until a restart; the names that are searched use up the threads
  of the node.
- **Discovered by:** TODO-1218, TODO-1230.
- **Status:** decided, **enforced**.

### TG-QRY-001: A query returns every matching row up to max_query_records, and says has_more when it clamps

- **Scope:** a query served by one node through `QueryService::subscribe_tail` and
  `run_dag_local`: one-shot and live snapshot, sorted and unsorted, and one-shot GROUP BY.
- **Statement:** with no limit, all `N` matching rows when `N <= max_query_records`, with
  `has_more` absent; else `max_query_records` of them with `has_more: true`. With a sort and
  a limit `L`, `min(N, L, max_query_records)` rows, with `has_more: true` and a `next_cursor` when
  more rows match. Over a map not written between the pages, paging on with the cursor within its
  TTL gives every row exactly once. With a limit and no sort, `min(N, L, max_query_records)` rows,
  with `has_more: true` when more rows match. A one-shot GROUP BY returns every group, up to
  `max_query_records`. A live subscription's window is seeded with every row of its snapshot.
  The mechanism: no queue of the DAG executor refuses an item; a stage that emits all its rows at
  once already holds them in memory.
- **Not claimed:**
  - Multi-node queries (TODO-1007).
  - A cursor for a clamped query with no limit or no sort (TODO-1006).
  - A row bound inside the DAG: the clamp cuts after the whole result is converted (TODO-1008).
  - A limited window refilling from the store (TODO-1005).
  - A bound on query memory.
  - Exactly-once paging under concurrent writes between pages: a row moved across the cursor is
    skipped or repeated.
  - A cursor past its TTL (`CURSOR_TTL_MS`): the next page is empty with `cursor_status` Expired.
- **Maintaining code:** `dag/executor.rs` (`VecDequeInbox`, `VecDequeOutbox`, `route_items`),
  `dag/types.rs` (`Outbox`), `service/domain/query.rs` (`subscribe_tail` and `scan`: the limit
  sentinel and the `max_query_records` clamp). Citations are line-number-free.
- **Enforcing test:** `tg_qry_001_every_row_at_4096`, `tg_qry_001_every_row_at_4097`,
  `tg_qry_001_every_row_at_10000`, `tg_qry_001_a_group_by_returns_every_group`,
  `tg_qry_001_a_cursor_pages_through_every_row`, `tg_qry_001_the_clamp_says_has_more`,
  `tg_qry_001_the_live_window_holds_every_row`, `tg_qry_001_a_captured_write_repaginates_a_large_page`,
  `an_overflow_sends_the_snapshot_then_the_overflow_and_drops_the_subscription` (`query.rs`) and
  `an_executor_run_returns_every_item` (`executor.rs`).
- **Violation consequence:** a query or live subscription silently returns fewer rows than match
  it, with no `has_more`, and the live window starts without the missing rows.
- **Discovered by:** TODO-1001; fixed by SPEC-420.
- **Status:** decided, **enforced**.

### TG-SORT-001: Query rows have one total order, and no value a client writes panics a server sort

- **Scope:** the order of query rows on one server version: the bounded scan (`FullScanPager`), the
  `Sort` vertex and the coordinator's global sort, the page cursor, the live window; the order
  the TypeScript client shows an online live query's rows in; and the rows a `sort` and a `limit`
  leave of the ones a device holds, for a plain query without a server. The agreement is over values as the
  store returns them; the totality over every value.
- **Statement:**
  (O1) a sort field names a top-level entry of the record's map, by its literal name (no dot path);
  the first matching entry counts; a record that is not a map has every field missing; the field
  `_key` is reserved and is the record's key, whatever the record holds under that name.
  (O2) ranks ascending: booleans < numbers < strings < missing.
  (O3) `false < true`.
  (O4) a number (any integer, F32, F64) is compared as `f64`, integers rounded to nearest;
  `-0.0 = 0.0`; `-Inf` first, `+Inf` after every finite number, every `NaN` (any sign or payload)
  after `+Inf` and equal to every `NaN`; two integers that round to the same `f64` tie; an F32 is
  widened exactly.
  (O5) strings compare by their UTF-8 bytes; a wire string that is not valid UTF-8 arrives as
  binary, that is, missing.
  (O6) nil, an absent field, array, map, binary and ext are missing and equal to each other.
  (O7) `desc` reverses a field's whole order: missing is first and `NaN` precedes the other numbers.
  (O8) fields decide left to right; a full tie is broken by the record key, ascending by UTF-8
  bytes in either direction; an aggregate row's key is its `__key`, unless a group-by column is
  named `_key`. Two rows with distinct keys are never equal.
  (O9) a cursor is a position in this order: the last row's sort values and its key. Its JSON form
  is missing → `null`, boolean → JSON boolean, string → JSON string, number →
  `{"f64": <u64 bits>}`, an object of exactly one entry; reading also accepts a plain JSON number,
  and every array and every other object is missing.
  (O10) with no sort field, the order is by key.
  No value a client writes makes a sort of query rows or of HNSW neighbour candidates panic.
- **Mechanism:** the order of one value is the derived `Ord` of `SortFieldValue`, so it is total by
  construction; `SortKey` and `is_after_cursor` add only the direction and the key. No user compares
  two sort values any other way. Neighbour candidates compare by `OrderedFloat`.
- **Not claimed:**
  - The exact order of integers above 2^53.
  - A value whose stored form differs from the written one (a u64 above `i64::MAX`, duplicate or
    non-string map keys) ranks on the live path as written (TODO-1085); it panics nothing.
  - `Date` values an earlier client wrote, which reached the server as `{}` (`TG-VAL-001`).
  - A projected query that omits a sort field: its cursor is built from the projected row
    (TODO-1083), and the client orders the projected rows, so the rows of a page are right but their
    order may not be, and an own write may be placed wrongly (TODO-1207).
  - `limit: 0` on the client: neither the server nor a device without one gives a row, but a live handle
    takes 0 for no limit and shows its own writes.
  - A record map with its own `_value` field (TODO-1084).
  - `execute_query`'s sort, which no client reaches (TODO-1087).
  - A mixed-version cluster, and a cursor carried across an upgrade or a rollback.
  - The order of an unsorted query on a cluster.
- **Maintaining code:** `query/sort_key.rs` (`SortFieldValue`, `SortKey`), `query/cursor.rs`
  (`is_after_cursor`, `build_next_cursor`), `query/window.rs` (`LiveWindow`), `dag/processors.rs`
  (`dag_row`, `SortProcessor`, `CursorProcessor`, `ScanProcessor`),
  `service/domain/index/hnsw/heuristic.rs` (`select_neighbors`),
  `packages/client/src/QueryHandle.ts` (`compareSortValues`, `sortKeyOf`, `sortedRows`).
- **Enforcing test:** `sort_key_order_is_total`, `two_rows_are_equal_only_with_one_key`,
  `extraction_maps_each_kind`, `the_cursor_codec_round_trips`,
  `is_after_cursor_equals_the_sort_key_order`, `an_older_cursor_is_read`,
  `a_crafted_cursor_value_is_missing`, `sort_order_vectors_hold`,
  `comparing_two_keys_does_not_allocate` (`sort_key/order_tests.rs`, the last run by hand),
  `the_paths_agree`, `the_paths_agree_through_the_service`, `no_batch_panics_the_window`,
  `the_bounded_scan_ranks_the_record_and_emits_the_row` (`sort_key/agreement_tests.rs`),
  `missing_sorts_first_under_desc`, `ties_use_the_record_key_not_a_field_named_key`,
  `a_scalar_record_has_no_fields`, `aggregate_rows_tie_by_group_key`,
  `paging_a_map_whose_records_hold_a_key_field_returns_each_row_once`,
  `paging_tied_groups_returns_each_group_once` (`processors.rs`),
  `select_neighbors_orders_nan_distances_last` (`hnsw/tests.rs`), and on the client
  `sortOrderVectors.test.ts` (the vectors of `sort_order_vectors_hold`), `sort by _key desc`
  (`QueryHandle.live.test.ts`), the vectors again over local rows in `filterVectors.test.ts`, and
  `live-query-order.test.ts` and `predicate-agreement.test.ts` on the real server.
- **Violation consequence:** a page, a live window and the next page disagree on a row, which is
  then skipped or repeated; a comparator that is not total can panic the sort, on a value any writer
  can store.
- **Discovered by:** TODO-1011; fixed by SPEC-437.
- **Status:** decided, **enforced**.

### TG-PRED-001: A filter means the same on the client and on the server, and a stored policy keeps its answers

- **Scope:** the `where` and the predicate of a query: `matchesFilter` of the client (the first list from
  the device, own writes, `allowLocal`) and `matches_query` and the `Filter` vertex of the server (live
  updates, first answers); a predicate alone, in `evaluatePredicate` of the TypeScript core (the
  better-auth adapter) and `evaluate_predicate` of the server (the filters of vector and hybrid search);
  and the conditions of permission policies, which the server evaluates with the same leaves. A query over
  HTTP `/sync` is evaluated as a `QUERY_SUB` (`TG-LIVE-006`).
- **Statement:** for a record and a filter a client can send, both give the same answer, the server's:
  (a) *Paths.* A dot is always a step into a field an object holds itself. Nothing is read from an array,
  a text or a prototype, and a field whose own name holds a dot is not tried. `auth.…` is a field too.
  (b) *Null.* A leaf other than `isNull` and `isNotNull` is false when its field is null or missing or
  its given value is null or absent; a null element of a given list matches nothing. `not` of such a leaf
  is true.
  (c) *Equality* is by content: texts, numbers, booleans, arrays, bytes, and objects whatever the order of
  their names. Any other value, which only a direct call can hold (`Date`, `Map`), equals nothing.
  (d) *Order* is among numbers, or among texts by code point; everything else has none.
  (e) *Text.* `like` knows `%` and `_`, neither of which stands for a line feed, no escape and no case.
  `startsWith`, `endsWith` and what `Predicates.contains` builds are literal and case-sensitive; the last
  is `or(containsAll [value], regex escaped-text)`, of operators every 2.x server knows. A `regex` that is
  exactly the escaped form of a text is searched as that text, whatever its length, not compiled.
  *What patterns may cost on the server* (`regex` and `like`, in queries, live queries, vector and hybrid
  searches). A predicate may hold 32 different patterns that need compiling. Together they may need 2 MiB
  compiled, in equal shares. The automata that the matcher builds for the words a pattern stands for are not
  held to that, and a short pattern can stand for many long words. So one pattern may
  take 4 MiB on the heap with them, and those of one predicate 8 MiB together; the largest
  without such words (`\w{40}`) takes 2.8. A pattern may also need no
  more than 2 MiB for one match. A predicate with more of any of these, or with a pattern that does not
  compile, is longer than 8 KiB as a regular expression or is named by a `valueRef`, is refused before
  anything is read: a query
  as in `TG-LIVE-006` (d), a search with `a regular expression of the predicate is invalid, or its patterns
  are too many or too large`. Each is compiled at most twice for a one-shot query and once for a vector
  search, a hybrid search or a pass of a live one, whatever the number of records.
  *Live queries* share a store of 40 MiB, in which a pattern counts with what it takes on the heap and its
  text, at least 16 KiB; the one used longest ago goes first. So each is compiled at most three times for a
  live query, whatever the number of writes, for as long as the patterns in use on the node fit into the
  store: 2,560 small ones, some 500 like `\w+`, some 15 of the largest. The widest predicate alone always fits. Beyond that the
  patterns that were dropped are compiled again at the next write that needs them, those of other live
  queries too. The store of the policies holds none of them.
  *Time.* For one record, compiled size times length of the text, summed over the leaves that are matched, is
  at most 4 GiB, a text that is searched counted as 16 bytes compiled and no pattern as less than 1 KiB. A
  leaf that would pass that is not matched and is unknown: the record is left out, also under `not`, unless
  the rest of the predicate decides.
  *Memory of matching.* A match works in a cache that no other match uses at the same time and that is
  kept for the next one. It is limited for each pattern by what its automaton needs at the start, and counted
  with the most it can come to: about 0.1 MB for an ordinary pattern, 0.6 for one with several `\w+`. The
  figure covers the lazy automaton in both directions and the slow matcher that takes over where that gives up,
  as at a `\b` beside a letter that is not ASCII, and what the branches of a pattern need. It has two
  conditions: the groups of a pattern are not kept, and the matcher that goes back in the text (the
  backtracker) is off, because its stack grows with the pattern times the text. That it is off is asserted in
  the ordinary tests; what it would take is seen only in the run by hand.
  *Room for a match.* A cache always has room for what a match holds, about 24 bytes for each state of the
  pattern and 8 for each of its branches, forwards or backwards, whichever is more. A pattern whose states need
  more than 256 KiB of that is matched without the lazy automaton. Both are decided before the first match. A
  pattern written in a policy may need 10 MiB compiled; its cache is never smaller than the limit it was
  compiled under, 2 MiB, or 10 where that is too little.
  *Caches.* A cache without room goes with its match, and the next one makes those that wait go too. One scan has 20 MiB for its
  caches and stays below 32 with its compiled patterns, not counting the records it holds, also one that several live hybrid searches share: it
  takes no further search once its patterns pass 4 MiB. The live queries have 56 MiB for theirs and stay below
  128 with their compiled patterns and the matches under way. That is room for the caches of some 600 ordinary
  patterns or some 150 with `\w+`; where more are in use, a match often has to build its cache again, which takes
  some tens of microseconds. What their store holds, caches included, stays when the
  clients have left, until other patterns take its place or the node restarts.
  (f) *`where`.* Each entry is an `eq` of its name and value, paths included, and all must hold; with no
  entry every record matches. If a query has `where` and a predicate, both must hold.
  (g) *The key.* `_key` in the `where` or the predicate of a query is the record's key, whatever the
  record holds under that name, and `_key.x` names nothing. A first answer asks the record itself and not
  the row that carries it, so a record that is not an object has no field `_value`. In the filters of
  vector and hybrid search, in a policy and in a direct call without a key `_key` is a field.
  (h) *Policies.* A condition answers as before (a) to (g) were stated, but that objects are compared as
  in (c), whatever the order of their names, because the store sorts them: a null element of a list
  equals a null, `auth` is the caller, every pattern is compiled, and a malformed node, and a record field
  where no record is shown, are unknown (`TG-AUTHZ-003`), which opens nothing. An allow that began to match
  would admit what it refused.
- **Not claimed:**
  - What differs between the two engines of regular expressions. The `differences` of the vectors give
    examples with both answers and are not a complete list; among them `\w`, `\d`, `\s`, `\b` beyond
    ASCII; `.` on a carriage return and on U+2028 and U+2029; inline flags, `\A`, `\z`, `\<` and `\>`,
    `\x{41}`, classes of POSIX; set operations (`&&`, `--`, `~~`) and nested classes; repeated
    quantifiers such as `a++`; lookaround and backreferences, which the server refuses (`TG-LIVE-006`).
    A pattern with `\p` or `\P` that the client's engine cannot read, such as `\p{Cyrillic}`, `\pL` or
    one with a `]` that closes nothing, throws there instead of being read without `\p`: the query then
    has no first list from the device and does not show its own writes before the server confirms them.
  - the limits of (e): a pattern refused by the server has a first list from the device, and a record whose
    text is too long for its pattern may be in that list until the server answers. `\w+` works up to about
    180 KB, `\w{40}` up to about 5 KB, `like '%machine learning%'` up to about 1.7 MB. Two writes at once may
    each compile a live query's pattern.
  - the 128 MiB of the live queries for every mix of patterns. The allocator was asked for 64 live queries with
    patterns of eleven kinds, 79 MiB at the most. For the caches at their
    limit the bound is their number times the figure of each, which was asked for by itself.
  - two sums of (e) with room to spare, though both were far below in what was measured. A shared scan: just
    below 4 MiB compiled, one predicate more of 8 and 20 of caches are 32, and a match without room for its
    cache adds up to 2. The live store: 40, 56 and 32 for the matches under way are 128, and a pattern that is
    dropped while a match uses it lives on until that ends, up to 4 MiB for each thread.
  - the time to refuse a large pattern: up to about 39 ms in a query too (`\w{400}`, on a Mac), less than the
    longest accepted one takes to compile.
  - what reading a pattern takes for a moment, also of one that is then refused, because its size is only known
    after that. It is not kept, and not part of the figures of (e).
  - the memory of several scans together. What an allocator keeps of memory that was given back is not
    counted.
  - what many costly queries take together. Each holds a scan permit (`TG-LIVE-006`) until its 30 s are over,
    and the queries of other clients wait for one; their writes do not.
  - `valueRef`, which the client ignores and offers nowhere, which the server refuses for `regex` and `like`
    in a query or search, and for whose `data._key` the first answer
    and the live updates of one query may differ; a field set to `undefined` inside an object
    given as a value, and `undefined` inside a list given to `equal` or `notEqual`, which the server
    receives as null; a lone surrogate; the indexed maps and scalar indexes, which nothing in production
    asks; a `like` pattern above an engine's size limit.
  - A 2.x server or client: they answer by their own rules.
- **Maintaining code:** `packages/core/src/predicate.ts` (`evaluatePredicate`, `matchesPattern`,
  `Predicates.contains`), `packages/core/src/deepEqual.ts` (`sameContent`),
  `packages/client/src/QueryHandle.ts` (`matchesFilter`); `service/domain/predicate.rs`
  (`evaluate_scoped`, `matches_query`, `record_field`, `query_equal`, `literal_text`, `evaluate_pattern`,
  `patterns_of`, `ClientPattern`, `QueryPatterns`, `LivePatterns`),
  `dag/converter.rs` (`filter_predicate`), `dag/processors.rs` (`FilterProcessor`).
- **Enforcing test:** the vectors `packages/core-rust/tests/fixtures/predicate_vectors.json`, read by
  `the_vectors_hold` (`service/domain/predicate/agreement_tests.rs`),
  `packages/core/src/__tests__/predicate-vectors.test.ts`,
  `packages/client/src/__tests__/filterVectors.test.ts` and, over a real server as first answers, live
  updates and offline, `tests/integration-rust/predicate-agreement.test.ts`; for (f) across a partition
  `a_nested_where_and_a_predicate_agree_across_partition_and_heal` (`sim/cluster.rs`); for a field
  `_key` `without_a_key_the_name_is_a_field`; for (c) and (e) at length
  `equal_objects_of_many_names_are_compared_without_a_nested_search` and
  `a_long_literal_pattern_is_searched_as_text`, and for the escapes the client rewrites
  `an_escaped_sign_is_the_sign_itself`; for the cost of patterns
  `a_predicate_has_two_mebibytes_for_its_patterns_in_equal_shares`,
  `a_pattern_named_by_a_reference_is_refused_in_a_query`, `a_pattern_has_one_size_whatever_its_limit`,
  `a_text_too_long_for_its_pattern_leaves_the_record_out`,
  `the_leaves_of_a_predicate_share_the_limit_of_a_record`,
  `the_store_of_the_live_queries_is_bounded_by_size`,
  `the_patterns_of_a_scan_and_their_caches_stay_below_32_mebibytes`,
  `the_live_queries_and_their_caches_stay_below_128_mebibytes`,
  `a_cache_is_used_by_one_match_and_dropped_without_room_or_when_broken`,
  `a_cache_keeps_nothing_for_the_groups_of_a_pattern`,
  `a_pattern_whose_states_fill_the_cache_has_no_lazy_automaton`,
  `the_words_of_patterns_are_limited_with_what_is_compiled`, `count_alloc_the_charge_covers_a_cache`,
  `count_alloc_reading_a_pattern_has_a_bound` and
  `count_alloc_a_scan_and_the_live_queries_keep_their_bounds` (the last three by hand, with the feature
  `count-alloc`),
  `a_client_pattern_means_what_it_means_to_regex` (`agreement_tests.rs`),
  `the_store_of_the_policies_holds_no_pattern_of_a_client`,
  `the_costliest_patterns_take_less_than_a_second_for_a_record` (`predicate.rs`, the last in a release build,
  by name), `a_query_compiles_its_patterns_a_fixed_number_of_times`,
  `a_query_with_a_refused_pattern_is_answered_with_an_error`,
  `a_query_whose_patterns_take_too_much_together_is_refused_on_an_empty_map`,
  `a_vector_search_compiles_the_patterns_of_its_filter_once` (`query.rs`),
  `an_exact_search_compiles_its_patterns_once_for_each_scan`,
  `a_hybrid_search_with_a_refused_pattern_is_an_error` (`search/mod.rs`); for (h) `policy_conditions_keep_their_answers`
  (`agreement_tests.rs`).
- **Violation consequence:** rows shown from the device vanish or appear when the server answers; a
  filter that matches too much shows, and through the better-auth adapter deletes, rows nobody named; a
  changed policy answer opens or closes data without anybody having edited the policy.
- **Discovered by:** TODO-1189, TODO-1179, TODO-1196.
- **Status:** decided, **enforced**.

### TG-RATE-001: The cost a frame presents to the budget it is charged to is not less than the number of client operations it hands to dispatch

- **Scope:** every inbound WebSocket frame that reaches the charge of the budget it is charged to
  (`TG-RATE-002`) in the read loop (`network/handlers/websocket.rs`): a message sent on its own,
  and a `BATCH` envelope with whatever it packs.
- **Statement:** for every inbound frame, the cost presented to the budget it is charged to is not
  less than the number of client operations the frame hands to dispatch. A **client operation**
  is one `ClientOp` of an `OP_BATCH`, one decoded entry of an `OP_BATCH`'s `opOriginFloors`
  (charged whether or not the caller has a scope; a scoped caller's entry inserts replay evidence
  like an op, `TG-SYNC-005` (i)), or one message that is not an
  `OP_BATCH`; it is counted
  once however many times dispatch is called with it. A frame the limiter refuses hands no
  operation to dispatch.
  How it is kept:
  (a) *Cost of one message.* An `OP_BATCH` costs the number of operations plus the number of
  decoded floors entries it carries, at least one; every other message costs one — an envelope
  found inside an envelope included.
  (b) *One decode, one value.* The read loop unpacks an envelope once, before the charge, and
  moves the unpacked value into the dispatch task. The cost is computed from the messages that
  value holds and is stored nowhere, and dispatch consumes those messages and reads no envelope
  bytes of its own. The unpacker is handed the envelope's `data` bytes and nothing else, so the
  count the envelope declares has no way into the cost.
  (c) *What an envelope costs.* The sum of what its decodable inner messages cost, plus one per
  framed item that does not decode, at least one. An envelope framing more than 8 192 items is
  not decoded at all, costs its framed item count, and is answered whole with one 413.
  (d) *A nested envelope* costs one token and is neither unpacked nor dispatched: an envelope is
  one level deep (`TG-DISP-001`, exception 3).
  (e) *Refusal.* A frame the bucket does not cover is answered with one 429 and dropped whole in
  the read loop; nothing of it reaches the dispatch task. The 429 for a single request of a map's
  sync walk names it and waits for a place in the outbound queue (`TG-SYNC-006`); any other is
  dropped when the queue is full.
- **Not claimed:**
  - **What the bucket takes for the cost presented, and any bound on operations per frame.** The
    bucket charges `min(cost, capacity)` (`network/rate_limit.rs`, `TokenBucket::covers` /
    `TokenBucket::consume`): a frame whose cost is above the burst passes on a full bucket and is
    charged the burst, top-level and enveloped alike. This entry is a statement per frame about
    the cost presented; what the bucket then does with it, and the rate that results over time,
    are outside it. Tracker TODO-797, which also holds the considered hard cap on operations per
    frame.
  - **A limiter configured with refill 0.** It answers yes and charges nothing
    (`network/rate_limit.rs`, `SubjectBudgets::handle_at` / `BudgetHandle::charge_at`). By
    configuration.
  - **`ORMAP_PUSH_DIFF`.** A message with N entries is one client operation by the definition
    above and costs one.
  - **The number of dispatch calls.** The per-op fallback dispatches an operation of a
    permanently refused sub-batch a second time, as a singleton, for the one token it was charged.
  - **An undecodable top-level frame,** which is dropped before the charge — except a `QUERY_SUB`
    answered by `TG-LIVE-006` (d), which costs one — **and decode before refusal:** an envelope the
    bucket then refuses has already been decoded. Tracker TODO-798.
  - **Cost by bytes or CPU.**
  - **An answer to a nested envelope or to an inner item that does not decode.** Still
    `TG-DISP-001`'s; tracker TODO-785.
- **Maintaining code:** `network/handlers/websocket.rs` — `message_cost`,
  `UnpackedEnvelope::unpack` and `UnpackedEnvelope::cost`, `InboundFrame::cost`, the charge and
  its `continue` in the read loop of `handle_socket`, `dispatch_envelope`;
  `network/rate_limit.rs` — `BudgetHandle::charge`. Citations are
  line-number-free, per `TG-OR-004`.
- **Enforcing test:** `an_enveloped_op_batch_costs_its_operation_count` and the four other unit
  tests of the table below, in `websocket.rs`'s test module, for clauses (a)–(d); and
  `tests/rate_limit_envelope_integration.rs`, **the only enforcer of the read-loop wiring** — of
  the cost the read loop presents and of clause (e). The unit tests never enter the read loop:
  a read loop that presented some other figure than the unpacked value's cost, or that sent the
  429 and dispatched the frame anyway, is green on all of them. All run in CI (`cargo test`).
  Held by the signature and not by a test: that the declared count is not read, and that the
  cost is of the list dispatched.
- **Violation consequence:** a peer packs operations so that they cost less than they are. Before
  this entry a frame `BATCH[ OP_BATCH(N) ]` presented a cost of one and dispatched N operations
  across the partition workers, N limited only by the 2 MB frame.
- **Discovered by:** the SPEC-384 planning read of the read loop (the charge counted an
  envelope's framed items without decoding them); left open by SPEC-384a2, fixed and catalogued
  by SPEC-385.
- **Status:** decided, **enforced** — by the tests below and, for the two properties named above,
  by the unpacker's signature.

| Enforcer | What it covers | Where it runs |
|----------|----------------|---------------|
| `an_enveloped_op_batch_costs_its_operation_count` | an envelope holding one `OP_BATCH` of 7 costs 7; one holding `OP_BATCH(3)`, `CLIENT_OP`, `OP_BATCH(0)`, `PING` costs 6. Shown red on the mutant where an inner `OP_BATCH` costs one inside the envelope's sum, and on the mutant where an empty `OP_BATCH` costs nothing | CI (`cargo test`) |
| `an_envelope_costs_what_its_messages_cost_on_their_own` | property, 256 generated envelopes under a fixed generator: 1 to 12 items — batches of 0 to 39 operations, single writes, pings, nested envelopes, items that do not decode — an arbitrary declared count, an optional truncated tail. The cost is the sum of what the items cost on their own, the held messages are the decodable items in order, and the operations held never exceed the cost. Shown red on the two mutants above and on those where an undecodable item is free, where the walk ends at the first undecodable item, and where a nested envelope's items are unpacked | CI (`cargo test`) |
| `an_envelope_never_presents_a_cost_below_what_it_dispatches` | through the real dispatch path: one envelope with two real batches, an empty batch, an undecodable item and a nested envelope presents a cost of 12 and hands 9 operations to the domain service. Shown red on the same five mutants | CI (`cargo test`) |
| `a_nested_envelope_costs_one_token_and_is_not_unpacked` | clause (d): cost 1, nothing dispatched, no frame, with both headers declaring a count that is not true. Shown red on the mutant that unpacks a nested envelope's items | CI (`cargo test`) |
| `an_oversized_envelope_is_not_decoded_and_is_refused_whole` | clause (c), the cap: 8 193 framed items, the first a real batch — nothing held, cost 8 193, one 413, nothing dispatched. Shown red on the mutant with the cap check removed | CI (`cargo test`) |
| `inbound_op_cost_counts_batch_ops` | the costs of single messages, and of envelopes whose items do not decode (50 items cost 50, none costs 1, a header declaring 99 over 3 items costs 3). Shown red on the mutants where an empty `OP_BATCH` costs nothing, where an undecodable item is free, where the walk ends at the first undecodable item, and — alone — on the mutant with no floor of one on an envelope's cost | CI (`cargo test`) |
| `tests/rate_limit_envelope_integration.rs` :: `an_enveloped_op_batch_drains_the_bucket_like_a_top_level_one` | **the cost the read loop presents**, through a real socket: an envelope holding one `OP_BATCH` of 100 drains a 100-token bucket, so both batches of 60 that follow are answered 429. Shown red, 20 of 20, on the tree before the fix (one 429), on the mutant where an inner `OP_BATCH` costs one, and — alone among all the tests — on the mutant where the read loop presents the framed item count instead of the unpacked value's cost. Control: `a_top_level_op_batch_drains_the_bucket` | CI (`cargo test`) |
| `tests/rate_limit_envelope_integration.rs` :: `a_refused_envelope_hands_nothing_to_dispatch` | **clause (e)**, through a real socket with a recording service behind a one-worker dispatcher: an envelope of 70 writes the bucket does not cover gets one 429 and not one of its writes is recorded — neither by the time a write sent after it is, nor by the time the recorder has then been silent for one second. Shown red, 20 of 20, on the mutant where the read loop sends the 429 and moves the frame to dispatch anyway, and on the one where it dispatches the refused frame 200 ms later from a task of its own — the only test that is, on either. Control: `an_admitted_envelope_hands_every_operation_to_dispatch` records all 70 with no 429. The zero is read twice. The first read, when the later write arrives, orders a dispatched write ahead of it only on one worker and on the single-threaded test runtime polling tasks in spawn order; the second, after the quiet period, does not depend on task order. A late write can only turn the test red, never green; a write dispatched later than the quiet period is still not seen | CI (`cargo test`) |
| nine one-change mutants, ten tests each | each mutant turned red exactly the tests named for it above and no other | one shot, at landing; not a guard |
| `a_floors_entry_costs_one_token_like_an_operation` | clause (a) for floors: a floors-only `OP_BATCH` of 1 entry costs 1, of 64 costs 64, 3 ops + 5 entries cost 8, an empty floors map costs nothing extra, no floors field costs nothing; an envelope holding [floors of 5, `OP_BATCH(3)`, `PING`] costs 9. Shown red on the tree before the floors charge (64 → 1, 8 → 3, 9 → 5) and on the mutants that leave the floors out and that take the larger of ops and floors instead of the sum | CI (`cargo test`) |
| `tests/rate_limit_envelope_integration.rs` :: `a_floors_frame_drains_the_bucket_by_its_entry_count` | **the floors cost the read loop presents**, through a real socket: a floors-only frame of 64 entries drains a 64-token bucket, so the `OP_BATCH(30)` after it is answered 429 (30 tokens of margin against the continuous refill). Shown red on the tree before the floors charge (no 429) and on the mutant that leaves the floors out. Control: `a_floors_frame_below_the_burst_leaves_room` (34 entries and 30 operations, no 429) | CI (`cargo test`) |

### TG-RATE-002: Every client op the node dispatches from a WebSocket frame or a `/sync` request is charged to one budget per subject (and, for a guest, also to its tenant's address budget)

- **Scope:** the node's op-rate budget table (`network/rate_limit.rs`, `SubjectBudgets`), its
  charge in the WebSocket read loop (`network/handlers/websocket.rs`, `handle_socket`) and its
  charge of a `/sync` request (`network/handlers/http_sync.rs`, `http_sync_handler`). The cost
  of a frame is `TG-RATE-001`'s; the cost of a request is (f).
- **Statement:**
  (a) *Key.* A caller with a verified token is keyed by its principal's (tenant, kind, `sub`);
  roles are not part of the key. A caller without one is keyed by its client address: the
  socket peer, or the rightmost `X-Forwarded-For` / `X-Real-IP` when `TOPGUN_TRUSTED_PROXY` is
  on; an IPv4-mapped IPv6 address is its IPv4 address, any other IPv6 address its /64. A guest
  also has a second key, its tenant and its client address, a key space apart from the
  anonymous callers'.
  (b) *Sharing.* The node has one table; each key has one bucket, and every connection and every
  `/sync` request of the key draws from it, so what one of them spends no other of the key can
  spend, and a reconnect finds the budget as it was left. A connection resolves its budget once,
  after the handshake, from the principal the handshake fixed; an in-band refresh, which cannot
  change the principal (`TG-AUTH-001`), is charged to that budget like any frame. A `/sync`
  request resolves its budget once, from the principal its token was verified to and its client
  address. A caller without a token exists only on a server without a secret: with one, the request
  is refused 401 before the charge (`TG-AUTH-003`).
  (c) *Guest charge.* A guest's frame or request is charged to both of its budgets or to neither:
  a charge one of them does not cover takes nothing from the other.
  (d) *Refusal.* A frame its budget does not cover is answered as `TG-RATE-001` (e) says — one
  `ERROR` 429 `rate limit exceeded, slow down`, the frame dropped whole, the connection kept —
  and counted in `topgun_op_rate_refusals_total{transport="ws"}`. A `/sync` request its budget
  does not cover is answered HTTP 429 with `Retry-After` in whole seconds (at least 1) and the
  body `{"code":429,"message":"rate limit exceeded, slow down"}`, hands no operation and no query
  to dispatch, and is counted in `topgun_op_rate_refusals_total{transport="http"}`. A request
  refused 401 or 400 is not charged.
  (e) *Eviction.* An entry is removed only when no handle on it is held and its bucket would be
  full, by a sweep that runs only inside a lookup (a connection's handshake or a
  `/sync` request), at most once per 10 s, so a removal changes no answer the table gives. As of
  the last lookup, the table holds the keys held by live connections plus the keys created or not
  yet full within the last `burst / rate + 10 s`; after the
  last lookup it keeps the entries it had, and it grows only by a lookup. Its entry count is the
  gauge `topgun_op_rate_subjects` (approximate between updates; the table's own count is exact).
  (f) *Cost of a `/sync` request.* One for each operation, each query and each decoded
  `opOriginFloors` entry it carries, at least one, saturating; an entry is charged whether or
  not the request is authenticated, and an authenticated one inserts replay evidence like an op
  (`TG-SYNC-005` (i)). A query is charged before it is decoded, so one that cannot be read costs
  the same.
- **Not claimed:**
  - **Per node.** In cluster mode each node keeps its own table; a principal connected to k nodes
    gets up to k budgets. Cluster-wide budgets need the control plane (TODO-850).
  - **A tenant-level ceiling,** and a bound on how many principals one tenant mints: an app
    backend can mint any number of guest `sub`s; the guest address budget bounds them per
    address, not per tenant. TODO-1042.
  - **Per-address limits for users.** A user is keyed by its subject only; the address budget
    applies to guests and anonymous callers. TODO-1042 keeps the per-IP connection caps.
  - **A hard cap on table entries.** A caller who can present many distinct verified principals
    or addresses within `burst / rate + 10 s` grows the table. Verified principals need the
    signing secret, but not a connection each: requests of many of them can share one kept-alive
    connection. Addresses need a TCP connection from each, to the node or to the trusted proxy,
    unless the header is forged (below): over one kept-alive connection each request can then
    carry another forged address. The window scales with `burst / rate`: rate 1 with burst 40 000
    keeps a drained key about 11 h.
  - **Anonymous callers behind an untrusted proxy** all share the proxy's address budget, and
    **guests of one tenant behind one NAT** share one guest address budget; set
    `TOPGUN_TRUSTED_PROXY=1` behind a proxy that overwrites the header.
  - **A forged `X-Forwarded-For`.** The trusted-proxy setting is one boolean, not a list of
    proxy addresses: with `TOPGUN_TRUSTED_PROXY=1`, a client that reaches the port directly,
    not through the proxy, can forge the header, mint address keys and dodge the address and
    guest budgets — as with the admin governor. Tracker TODO-1075.
  - **One budget per person.** A server without a secret cannot tell persons apart: a caller has
    the budget of each address it sends from.
  - **IPv6 keying differs from the governor:** the budget keys IPv6 by its /64, the admin
    governor by the full address.
  - **No client address** (an embedder that serves the router itself without connect info):
    every anonymous caller shares one budget, and every guest of a tenant shares that tenant's;
    one `WARN` per table says so. The shipped binary and both `NetworkModule` serve paths (plain
    and TLS) serve with connect info.
  - **Memory per connection and per subject** is argued from type sizes (about 150–220 B per
    distinct live subject), not measured: no per-connection memory baseline exists.
  - **Frames and requests that are not charged:** Phase-1 frames before authentication (bounded
    by `auth_timeout`), `DEVICE_HELLO` (handled before the charge), an undecodable frame or body,
    cluster peer traffic (`handle_socket` registers only `ConnectionKind::Client`), and server-internal dispatch with
    no caller (the expiry sweep dispatches through the dispatcher directly).
  - **Work before a refusal.** A `/sync` request's token verification, custom validator
    included, and the decode of its body (at most 2 MiB) run before the charge can refuse it.
  - **The cost clamp:** a frame or request above the burst passes on a full bucket and is charged
    the burst (`TG-RATE-001`, TODO-797). One that costs the burst or more needs a full bucket, so
    other traffic of the subject can keep it refused for as long as that traffic lasts; the HTTP
    client sends its whole queue as one request. The same holds for any request costing more than
    one while the subject's other traffic, empty polls of another of its clients included, takes
    each token as it refills.
  - **An in-band refresh** is charged to the shared budget and can be refused because another
    connection or a `/sync` request of the same principal spent it; that connection then closes at
    `exp` plus the leeway with `4401` and the client reconnects.
  - **`topgun_op_rate_subjects` is approximate** between updates; the table's own count is exact.
  - **`Retry-After` is a hint,** not a reservation; the WebSocket 429 carries none; the TS client
    does not read the header and reports a refused `/sync` as a disconnect (TODO-1073). The HTTP
    provider re-sends the refused request's operations first on its next poll, and a `SyncEngine`
    on it re-establishes at the first answered request, also when the refused one was its first.
    It then re-subscribes its queries, which with a budget of `rate × pollInterval ≤ 1` may be
    refused again without end.
  - **Contention among connections of one subject** (and among one tenant's guests from one
    address) is argued, not measured: no load-harness scenario shares a `sub` across connections
    without being throttled.
  - **The sweep's cost** on the handshake or `/sync` request that runs it (it visits every entry,
    one shard at a time) is argued, not measured.
  - **A guest that becomes a user** is a new principal (the kind differs) and starts with a full
    subject budget; the guest's budgets are evicted once full and unheld. Its transient sum is at
    most two subject bursts.
  - **One MCP server process** uses one token, so all its tools share one budget.
- **Maintaining code:** `network/rate_limit.rs` — `CallerKeys::for_caller`, `client_address`,
  `SubjectBudgets::handle_at` and its sweep, `BudgetHandle::charge_at`, `TokenBucket::refill_at`;
  `network/handlers/websocket.rs` — the client address resolved in `ws_upgrade_handler`, the
  handle resolved after Phase 1 and the charge in the read loop of `handle_socket`;
  `network/handlers/http_sync.rs` — `sync_cost` and the charge in `http_sync_handler`;
  `bin/topgun_server.rs` — `OpRate`; `network/module.rs` — `serve_tls` and `serve_plain` serving
  with connect info; `network/handlers/mod.rs` — `AppState::op_budgets`,
  `AppState::op_budgets_for`. Citations are line-number-free, per `TG-OR-004`.
- **Enforcing test:** the unit tests of `network/rate_limit.rs` for (a), (c) and (e) and the table
  arithmetic, and `tests/rate_limit_subject_integration.rs`, through real sockets, for (b), (c)
  and (d) on the read loop and on `/sync`; the unit tests of `network/handlers/http_sync.rs` for
  (d) and (f) on `/sync`, `a_sync_requests_floors_entries_are_charged` and
  `a_sync_requests_floors_entries_drain_the_budget` among them; `serve_tls_passes_the_peer_address` and
  `the_module_table_uses_the_configured_rate` in `network/module.rs`; the `op_rate_*` tests
  of `bin/topgun_server.rs` for the two variables. All run in CI (`cargo test`).
  `tests/integration-rust/rate-limit-subject.test.ts` proves the shipped binary (CI,
  `pnpm test:integration-rust`).
- **Violation consequence:** a caller multiplies its op rate by the number of connections it
  opens, or by the guest `sub`s its app backend mints, or sends past it over `/sync`; or a
  reconnect refills a spent budget.
- **Discovered by:** the per-connection limiter recorded in `TG-RATE-001`'s Not claimed and in
  the tenant-placement research; landed by SPEC-434a for the WebSocket path and by SPEC-434b for
  `/sync`.
- **Status:** decided, **enforced** on both paths — by the tests below.

| Enforcer | What it covers | Where it runs |
|----------|----------------|---------------|
| `a_principal_key_ignores_roles`, `tenant_kind_and_id_each_split_the_key` | (a): roles are not part of a key; tenant, kind and `sub` each split it. Shown red on the mutant that keys by roles | CI (`cargo test`) |
| `a_guest_has_a_guest_address_key_and_a_user_none`, `a_guest_address_is_not_the_anonymous_address` | (a): a guest has a second key per tenant and address, apart from the anonymous address; a user has none. Shown red on the mutant that gives a guest no address key | CI (`cargo test`) |
| `an_ipv6_host_is_keyed_by_its_64_prefix`, `a_mapped_ipv4_is_the_ipv4_key` | (a): IPv6 by its /64, a mapped IPv4 as IPv4. Shown red on the mutant that keys IPv6 by the full address | CI (`cargo test`) |
| `forwarded_headers_count_only_when_trusted`, `no_peer_is_the_unknown_address` (`network/rate_limit.rs`) | (a): the client address — forwarding headers only when trusted, the rightmost entry; no peer is the unknown address | CI (`cargo test`) |
| `crossing_instants_never_refill_twice` | a shared bucket's `last_refill` never moves back. Shown red on the mutant that assigns `last_refill = now` | CI (`cargo test`) |
| `two_handles_of_one_key_share_one_bucket`, `distinct_keys_are_independent`, `a_disabled_table_allows_and_holds_nothing` | (b) on the table: handles of one key share one bucket; refill 0 allows every charge and holds no entry. Shown red on the mutant that creates a fresh bucket per handle | CI (`cargo test`) |
| `concurrent_charges_never_overspend` | (b): 8 threads × 1 000 charges of 1 on one key with burst 1 000 at one instant are allowed exactly 1 000 times. Shown red on the mutant that reads and writes the bucket outside its lock | CI (`cargo test`) |
| `a_guest_charge_is_all_or_nothing`, `guests_of_one_tenant_and_address_share_the_guest_budget` | (c): a charge the guest address budget refuses takes nothing from the subject budget; guests of one tenant and address share it, other tenants, users and anonymous callers do not. Shown red on the mutant that consumes the subject budget before the guest address one is checked | CI (`cargo test`) |
| `retry_after_is_the_deficit_over_the_rate_rounded_up`, `retry_after_is_never_zero` | the refusal's retry hint: the deficit over the rate, rounded up, at least 1 s. Shown red on the mutant that rounds down | CI (`cargo test`) |
| `a_sweep_removes_full_unheld_buckets_only`, `a_held_entry_is_never_evicted`, `eviction_is_unobservable`, `a_sweep_runs_at_most_once_per_interval` | (e): only full unheld buckets are removed, at most once per interval, and a table swept after every charge answers as one that is not. Shown red on the mutants that evict without the "would be full" test, without the holder test, and that never sweep | CI (`cargo test`) |
| `the_subjects_gauge_follows_the_table`, `the_unknown_address_warns_once` | (e): the entry gauge and both refusal series render at zero from construction; the gauge follows inserts and sweeps; one `WARN` per table for an unknown address | CI (`cargo test`) |
| `tests/rate_limit_subject_integration.rs` :: `two_connections_of_one_principal_share_one_budget`, `a_reconnect_does_not_refill_the_budget`, `no_auth_connections_from_one_address_share_one_budget` | **(b) through the read loop**, real sockets: two connections of one principal, a reconnect, two anonymous connections of one address each find the budget the other spent; control: another `sub` does not. Shown red on the mutant that keeps a budget per connection | CI (`cargo test`) |
| `tests/rate_limit_subject_integration.rs` :: `tenant_and_kind_split_the_budget` | (a) through the read loop: one `sub` as a user of two tenants and as a guest gets three budgets. Shown red on the mutant that keys a principal by its `sub` only | CI (`cargo test`) |
| `tests/rate_limit_subject_integration.rs` :: `guests_of_one_address_share_one_guest_budget` | **(c) through the read loop**: a second guest `sub` of the tenant from the address is refused; a guest of another tenant and a user are not. Shown red on the mutant that charges a guest on its subject only | CI (`cargo test`) |
| `tests/rate_limit_subject_integration.rs` :: `an_in_band_refresh_is_charged_to_the_shared_budget` | (b): a refresh on a second connection is refused by the budget the first spent, not acknowledged, and the connection stays open; sent again after a refill it is acknowledged | CI (`cargo test`) |
| `tests/rate_limit_envelope_integration.rs` :: `a_refused_envelope_hands_nothing_to_dispatch` | (d): a refused frame hands nothing to dispatch (`TG-RATE-001` (e)). Shown red on the mutant that dispatches the refused frame | CI (`cargo test`) |
| `serve_tls_passes_the_peer_address` (`network/module.rs`) | `NetworkModule`'s TLS path serves with connect info and builds its TLS configuration: a handler sees `127.0.0.1`. Shown red on the mutant that serves without connect info and on the one without the crypto-provider install (rustls panics) | CI (`cargo test`) |
| `the_module_table_uses_the_configured_rate` (`network/module.rs`) | `NetworkModule` builds its table from the configuration it was given. Shown red on the mutant that builds it from the default | CI (`cargo test`) |
| `an_unparsable_rightmost_entry_is_no_forwarded_address` (`network/rate_limit.rs`) | (a): behind a trusted proxy only the rightmost `X-Forwarded-For` entry is read; `1.2.3.4, unknown` and `1.2.3.4, 5.6.7.8:443` are the peer, or `X-Real-IP` when it parses. Shown red on the mutant that walks left to the first entry that parses and on the one that ignores `X-Real-IP` when the header is present but its rightmost entry does not parse | CI (`cargo test`) |
| `tests/rate_limit_subject_integration.rs` :: `an_untrusted_forwarded_header_does_not_split_the_budget`, `a_trusted_forwarded_header_is_the_client_address` | **(a) at the upgrade handler**, real sockets: without a trusted proxy two connections with different `X-Forwarded-For` are the one peer; with one, a forwarded address equal to the peer's shares its budget and another forwarded address does not. Shown red on the mutant that passes no peer and on the one that always trusts the header | CI (`cargo test`) |
| `tests/rate_limit_subject_integration.rs` :: `a_websocket_refusal_is_counted` | (d): one refused frame renders `topgun_op_rate_refusals_total{transport="ws"} 1`. Shown red on the mutant without the increment | CI (`cargo test`) |
| `a_sync_request_costs_its_operations_and_queries`, `an_empty_poll_costs_one`, `a_huge_request_cost_saturates` (`network/handlers/http_sync.rs`) | (f): one per operation and per query, at least one, saturating; a query that cannot be read costs one too. Shown red on the mutants that cost the operations only, that drop the floor, and that wrap instead of saturating, in that order | CI (`cargo test`) |
| `a_refused_sync_request_is_429_with_retry_after_and_dispatches_nothing` (`network/handlers/http_sync.rs`) | **(d) on `/sync`**: 429, `Retry-After` of the deficit, the JSON body, no operation and no query recorded, no token taken. Shown red on the mutants that charge after the operations' dispatch, after both dispatches, and that answer 200 with an in-body error | CI (`cargo test`) |
| `a_sync_requests_floors_entries_are_charged`, `a_sync_requests_floors_entries_drain_the_budget` (`network/handlers/http_sync.rs`) | (f) for floors: 64 entries cost 64, 2 operations + 1 query + 3 entries cost 6, an empty floors map costs 1; with paused time and a 64-token budget, a request of 64 entries is answered 200 and the next request of one operation 429, with nothing dispatched. Shown red on the tree before the floors charge (1, 3; 200) and on the mutant that leaves the floors out of `sync_cost` | CI (`cargo test`) |
| `require_auth_answers_401_before_any_charge`, `a_secret_answers_401_before_the_decoding_and_any_charge`, `a_malformed_body_is_not_charged`, `a_router_without_connect_info_still_answers` (`network/handlers/http_sync.rs`) | (d): 401 and 400 are answered before the charge; a router served without connect info answers. Shown red on the mutants that charge before `enforce_auth` (the first two), that charge before the decode, and that make the peer address a mandatory extractor, in that order | CI (`cargo test`) |
| `tests/rate_limit_subject_integration.rs` :: `websocket_and_sync_of_one_principal_share_one_budget`, `a_sync_flood_is_throttled` | **(b) across the transports**: `/sync` finds what the socket spent and the socket what `/sync` spent; another `sub` does not; a flood gets the burst plus the refill. Shown red on the mutant with a separate table for HTTP (the first) and on the one that answers 200 (both) | CI (`cargo test`) |
| `tests/rate_limit_subject_integration.rs` :: `an_anonymous_sync_request_is_keyed_by_its_address`, `an_untrusted_forwarded_header_does_not_split_the_sync_budget`, `a_trusted_forwarded_header_is_the_sync_client_address` | **(a) at `/sync`**: on a server without a secret a request is its client address, the one an anonymous socket is; with a secret a missing and a refused token are 401, however many are sent; a forwarding header counts only when trusted. Shown red on the mutants that pass no peer, that always trust the header, and that never trust it, in that order | CI (`cargo test`) |
| `tests/rate_limit_subject_integration.rs` :: `a_guest_sync_request_is_charged_to_the_guest_address_budget` | **(c) at `/sync`**: a second guest `sub` of the tenant from the address is refused what the first spent on a socket. Shown red on the mutant that passes no address for a guest | CI (`cargo test`) |
| `tests/rate_limit_subject_integration.rs` :: `a_sync_refusal_is_counted` | (d): one refused request renders `topgun_op_rate_refusals_total{transport="http"} 1`. Shown red on the mutant without the increment | CI (`cargo test`) |
| `op_rate_unset_is_the_default`, `op_rate_set_reaches_the_connection_settings`, `op_rate_unparseable_warns_and_falls_back`, `op_rate_zero_disables` (`bin/topgun_server.rs`) | the two variables: default, parse rule, `0`. The boot line's fields are in `the_boot_summary_carries_the_effective_stall_bound_and_delta_framing_switch`. Shown red on the mutants that ignore the variables (the second to fourth and the boot line), that fall back without a warning (the third), that read `0` as the default (the fourth), and that print the wrong value on the boot line | CI (`cargo test`) |
| `tests/integration-rust/rate-limit-subject.test.ts` | the shipped binary with the two variables set: three connections of one `sub`, a `/sync` flood, `/sync` after a socket, a second `sub`, and the operations of a refused request of the HTTP client arriving after the refill, each in exactly one request that was not refused, with a write made after that recovery arriving too. Shown red on the mutants that ignore the variables and that do not hand them to the server | CI (`pnpm test:integration-rust`) |
| twenty-three one-change mutants at the WebSocket landing, twenty at the `/sync` landing | each turned red the tests named for it above | one shot, at landing; not a guard |

### TG-ENG-001: A `KvEngine` write batch is atomic and ordered, also for a concurrent reader; `shutdown` keeps every returned batch

- **Scope:** every implementation of the byte-level engine boundary `KvEngine`
  (`storage/datastores/kv_engine.rs`): the reference engine `MemKvEngine`, `RocksKvEngine` (the
  server's store) and `RedbKvEngine` (the source of the one-time engine migration).
- **Statement:** the ops of one `write` apply in batch order (a later op on a key wins; a range
  delete removes keys put earlier in the batch). A batch holding a range delete with
  `start > end` is refused with `InvalidArgument` and nothing of it is applied. When `write`
  returns `Ok`, every later read of the process sees all of the batch, also when it was written
  with `sync = false`, and no reader ever sees a strict subset of a batch: a snapshot contains each
  batch whose `write` overlapped it wholly or not at all. After `shutdown` returned and the engine
  was dropped, an engine opened on the same files holds every batch whose `write` returned before
  `shutdown`. After a crash the durable state is the result of a prefix of the called batches, each
  whole, containing every batch made durable by a returned `sync = true` write or `sync()`. On
  RocksDB, under a process crash (`kill -9`: the page cache survives), the recovered state holds
  every batch whose `write` returned, synced or not — the capability
  `unsynced_write_survives_process_crash` that lets a flush pass commit without an engine sync
  under an attached WAL (`TG-WAL-003`).
- **Not claimed:** `Eventual` durability; a power loss on RocksDB — its crash target models a
  process crash only: the image is every file of the database directory, the engine's own WAL
  included, copied after `cancel_all_background_work(true)` stopped its flush and compaction
  threads, with no flush for the occasion; device
  reordering across a completed `fsync` (redb's own assumption). The crash model is "everything
  written after the last sync may be lost, whole, per write or per 512-byte sector"; the file's
  length changes only by a kept `set_len`, never by a kept write past the end. redb runs with its
  default one-phase commit.
- **A crash while the file grows:** covered by the statement for this build. Unmodified redb 2.6.3
  can keep, after such a crash, the header with the grown layout and lose the growth, and then
  panics inside its open (`page_manager.rs:243`) on every start although the durable state is
  intact. The vendored redb (`packages/server-rust/vendor/redb-2.6.3`) carries the upstream fix
  that syncs the file length right after every growth, before the grown layout can reach the
  header, so this build no longer leaves such a file. A file left by an older binary is still
  refused with exit 1 and one ERROR line naming it (`open_redb` in `redb_engine.rs`, shown by
  `a_store_file_shorter_than_its_layout_is_refused_with_exit_1_and_left_unchanged` in
  `tests/redb_open_panic.rs`). A redb panic after the open is deliberately not caught: redb's own
  invariants are broken and the process must not go on, so it still exits 101. `k08` and `k09`
  crash a workload of 4 durable batches of 10 000 rows of 60 random bytes that grows the file
  after its first batch: `k09` at every 7th backend op (about 207 points × 3 modes), `k08` at every
  161st (9 points × 3 modes). Without the fix, one counting run at every 7th op had 35 kept-write
  and 16 torn-sector images panic in the open, and `k08` failed in 24 of 25 runs; with it, none.
  Which images panic varies from run to run: redb iterates hash sets with a per-process random
  order, so the op sequence of a run differs. `k03`/`k04` do not grow the file inside an unsynced
  window.
- **Maintaining code:** `kv_engine.rs` — `MemKvEngine::write` (one lock acquisition per batch) and
  `MemKvEngine::shutdown`; `rocks_engine.rs` — `RocksKvEngine::write` (validation, then one
  RocksDB `WriteBatch`), `sync`, `shutdown` (the engine WAL flushed and synced); `redb_engine.rs` — `RedbKvEngine::write` (validation, then one write
  transaction), `sync`, `shutdown` (sync, then drop the database).
- **Enforcing test:** `k01_the_crashable_backend_keeps_synced_and_drops_unsynced_writes` (the crash
  model, its length rule included), `k03_redb_every_crash_point_recovers_a_prefix_that_holds_every_durable_batch`,
  `k04_redb_random_crashes_recover_a_prefix_that_holds_every_durable_batch`,
  `k05_mem_crashes_recover_a_prefix_that_holds_every_durable_batch`,
  `k08_redb_crashes_while_the_file_grows_recover_a_prefix_that_holds_every_durable_batch`,
  `k09_redb_every_seventh_op_of_a_growing_workload_recovers_a_prefix_that_holds_every_durable_batch`
  (ignored; run with `--ignored`),
  `k10_rocksdb_every_crash_point_keeps_every_returned_batch`,
  `k11_rocksdb_random_crashes_keep_every_returned_batch`,
  `k13_rocksdb_crashes_during_flushes_keep_every_returned_batch` (64 KiB memtables, so the image
  is taken with flushes and compactions in flight) — in `storage/datastores/kv_crash_tests.rs`;
  `c04_batch_ops_apply_in_order`,
  `c05_a_batch_with_an_invalid_range_changes_nothing`,
  `c25_a_concurrent_reader_never_sees_part_of_a_batch`,
  `m03_a_reader_never_sees_a_batch_parked_between_its_ops`,
  `r01_a_reader_never_sees_part_of_a_batch_while_its_commit_syncs`,
  `c24_the_engine_matches_the_model`, `c27_shutdown_then_reopen_keeps_every_returned_batch` — in
  `storage/datastores/kv_conformance.rs`. The `c` cases run for every engine; `m03` parks a mem
  write between its first and second op and reads from another thread; `r01` parks redb's durable
  commit inside `sync_data` and reads at every park. `k03` kills redb at every backend op of a
  fixed 12-batch workload over an in-process backend that loses unsynced writes (dropped, kept per
  write, or torn per sector) and also checks a never-armed run recovers exactly the durable
  prefix; `k04` does the same at random ops of 200 seeded workloads (`k04b`, ignored, 10 000);
  `k05` crashes the reference engine keeping every number of whole unsynced batches.
- **Violation consequence:** a record layer built on the engine would expose half of a multi-key
  update to a reader, or lose acknowledged batches across a clean restart.
- **Discovered by:** SPEC-394a (the boundary's contract).
- **Status:** decided, **enforced** for the three engines (RocksDB under the process-crash model
  only). `k08` is red on unmodified redb 2.6.3 (a panic at
  `page_manager.rs:243` in the open) in 24 of 25 runs. Shown red on one-change mutants: a batch
  applied op by op (mem), one commit per op (redb, `r01`, 10 of 10 runs, each ending `FAILED`), the
  database forgotten instead of dropped (redb, `c27`). A14 (Mem lock per op) is killed
  deterministically by `m03_a_reader_never_sees_a_batch_parked_between_its_ops`, 10 of 10;
  `c25_a_concurrent_reader_never_sees_part_of_a_batch` is a probabilistic smoke test (A14 killed in
  8 of 10 runs at its frozen iteration count) and is not counted as A14's killer.

### TG-ENG-002: A snapshot is a consistent point-in-time view, iterated in byte order; a prefix walk follows the page and walk rules

- **Scope:** `KvEngine::snapshot`, `KvSnapshot::get` / `iter`, `KvEngine::scan_prefix` of every
  engine (both engines here use the trait's default `scan_prefix`).
- **Statement:** every ordered view is strictly ascending by unsigned byte-lexicographic order. A
  snapshot never sees a put, delete or range delete made after it, and none of its iterators is
  affected by writes made while it runs; of two snapshots taken one after the other by one thread
  the later contains every batch of the earlier. `iter` honours an inclusive start, an exclusive
  end and open bounds. `scan_prefix` returns the keys under the prefix greater than its cursor, at
  most `limit`, from one snapshot; its `resume_after` is `Some(last key)` iff the page is full. A
  walk returns a key at most once and returns it iff it is present in the snapshot of the call
  whose page interval contains it: a key present for the whole walk exactly once, a key put behind
  the cursor never, and deleting the cursor key changes nothing for later pages.
- **Maintaining code:** `kv_engine.rs` — the default `KvEngine::scan_prefix` and
  `prefix_successor`, `MemKvEngine::snapshot` (an immutable copy) and its snapshot's `iter`;
  `redb_engine.rs` — `RedbKvEngine::snapshot` (a held read transaction) and its snapshot's `iter`.
- **Enforcing test:** `c09_iteration_is_in_ascending_byte_order`,
  `c11_a_snapshot_does_not_see_writes_made_after_it`,
  `c12_an_iterator_is_unaffected_by_writes_made_while_it_runs`,
  `c14_scan_prefix_pages_cover_every_key_once`,
  `c26_a_cursor_walk_with_writes_between_pages_follows_the_page_rule`,
  `c24_the_engine_matches_the_model` — in `storage/datastores/kv_conformance.rs`, for every engine.
- **Violation consequence:** a scan resumed by key would skip or repeat records after concurrent
  writes, or a reader would mix two points in time.
- **Discovered by:** SPEC-394a.
- **Status:** decided, **enforced**. Shown red on one-change mutants of the cursor (inclusive
  resume bound, restart on a deleted cursor key, one-key look-ahead, open upper bound, a successor
  without the `0xFF` strip) and of the snapshot (live reads, a fresh read transaction per `iter`,
  an inclusive end bound).

### TG-ENG-003: An engine refuses what it does not offer, typed, without side effects; a broken engine says so by type

- **Scope:** `KvEngine::capabilities` and every call of an operation an engine may not offer
  (today only `ingest`); the error mapping of `RedbKvEngine`.
- **Statement:** an operation an engine does not offer returns `KvError::Unsupported(capability)`
  whatever its arguments, changes nothing and never panics, and `capabilities()` says so in
  advance; an operation declared present is not refused. `KvError::Broken { cause }` is returned
  only for what `TG-WB-010` treats as fatal for the process (an I/O error, a previous I/O error,
  corruption, a poisoned lock), decided from a typed classification — the engine's error type, or
  the error-kind enum its binding library exposes — and never from error text; everything else is
  `KvError::Other`. For redb the cause is the one the production store's `broken_cause` gives,
  because the engine calls that function.
- **Maintaining code:** `redb_engine.rs` — `RedbKvEngine::capabilities`, `RedbKvEngine::ingest`,
  `kv_from_storage`, `kv_from_commit`, `kv_from_transaction`, `kv_from_table`; `redb.rs` —
  `broken_cause`.
- **Enforcing test:** `c17_ingest_replaces_a_range_or_is_refused_as_unsupported`,
  `c18_capabilities_are_truthful`, `r02_a_latched_engine_reports_broken_previous_io`,
  `r03_storage_errors_map_to_their_broken_cause`,
  `r04_redb_ingest_is_refused_as_unsupported_and_never_panics` — in
  `storage/datastores/kv_conformance.rs`.
- **Violation consequence:** a caller would depend on an operation that is not there, or a broken
  store would be retried for ever instead of stopping the node (exit 72).
- **Discovered by:** SPEC-394a.
- **Status:** decided, **enforced**. Shown red on one-change mutants: a capability declared
  present while refused, a panicking `ingest`, an argument check before the capability check,
  `PreviousIo` mapped to `Other`.

### TG-ENG-004: A record's engine key is `keyspace ‖ hash_to_partition(key) ‖ map_id ‖ key`, and a map's scan walks it in `(partition, key)` order

- **Scope:** `EngineMapDataStore` and the record-key codec of `engine_store.rs`.
- **Statement:** a record of map `m`, key `k` lives at exactly one engine key,
  `0x10 ‖ p(k) ‖ id(m) ‖ k` for the primary keyspace and `0x11 ‖ …` for the backup one, where
  `p = topgun_core::partition::hash_to_partition` (u32 BE) and `id(m)` is the map's registry id
  (u32 BE). The encoding is injective and decodes back; the keys under a `keyspace ‖ p ‖ id`
  prefix are exactly that triple's keys. A map's scan walks the 271 partitions in sequence from
  one snapshot, so its rows come in `(partition, key)` order — the byte order of their engine
  keys; a returned cursor is the engine key of the last row of its batch, and a resume starts
  strictly after it. `PARTITION_THEN_KEY` positions (`p ‖ key bytes`) agree with that order, so the
  store declares it and the four clauses of the scan-order contract hold (`TG-WB-008`).
  The applied watermark of WAL partition `p` lives at `0x20 ‖ p ‖ "applied"` (`p` u32 BE), its
  value the sequence as u64 BE; an absent row means 0. That partition is the WAL partition
  `fnv1a("{map}:{key}") % 271`, which differs from the record partition above until TODO-843.
  A **removed key** lives at `0x13 ‖ p(k) ‖ id(m) ‖ k`, with the record partition; its value is the
  stamp of its remove, millis u64 BE ‖ counter u32 BE ‖ node id UTF-8. A `commit` puts it in the
  batch that deletes the record, for a remove that carries a stamp and whose map has an id; every
  other remove leaves the row as it is. A row says that the key was removed, never that it holds
  no record now: a later put leaves it. Only `load_removed`, the clean-up and `drop_map` read or
  delete these rows, so no scan, leaf listing or count meets them, and a row that does not decode is
  an error, never "not removed". The clean-up (`reclaim_removed`, in the WAL collection tick) drops a
  row more than 30 days after its stamp and, in a map where the last whole walk left more than
  1 000 000 rows, the oldest days beyond that number, never those of today and yesterday. One call
  walks at most 50 000 rows, or 8 MiB of them, and goes on where the last one stopped; a walk begins
  at most once an hour, or when the clock was set back; each row is read again under the commit lock
  before its delete, at most 1 000 per hold.
- **Maintaining code:** `engine_store.rs` — `RecordKey::{encode, decode}`, `PARTITION_THEN_KEY`,
  `partition_range`, `resume_partition`, `scan_from`, `enumerate_leaves`, `visit_records`; for the
  removed keys `removed_row_key`, `decode_removed_value`, `RecordOp::Removed`, `load_removed`,
  `reclaim_removed_within`; `write_behind.rs` — `remove_marked`, `remove_all`, `load_removed` (the
  stamp of a buffered remove); `wal/mod.rs` — `batch_writes`, `reclaim_removed`.
- **Enforcing test:** `s01_record_key_golden_vectors`,
  `s02_record_key_encoding_is_injective_and_decodes_back`,
  `s03_a_record_key_prefix_holds_exactly_its_triple`,
  `s04_the_partition_is_hash_to_partition_of_the_user_key`,
  `s11_a_scan_returns_keys_of_every_partition_in_partition_then_key_order`,
  `s12_each_cursor_is_the_engine_key_of_the_last_row_and_a_resume_is_strictly_after_it`,
  `s28_a_write_behind_scan_over_the_engine_store_emits_a_key_at_a_partition_boundary_once`,
  `s31_a_cursor_of_another_map_or_keyspace_fails_the_scan`,
  `s32_partition_then_key_positions_agree_with_engine_key_order` — in
  `storage/datastores/engine_store_tests.rs`, each over the in-memory, redb and RocksDB
  engines (`mem`, `redb`, `rocksdb` arms). The removed keys: the module `removed_keys` there
  (`r01_a_stamped_remove_leaves_its_row_and_no_other_remove_does` to `r14_…`), over the in-memory
  and RocksDB engines, but for `r02`, `r11` and `r13` (in-memory only) and `r14` (the limits, no
  engine); `b21_a_buffered_remove_answers_its_stamp_and_an_unstamped_one_keeps_it` and
  `b22_a_put_over_a_buffered_stamped_remove_leaves_a_record_and_no_stamp`
  (`write_behind_batch_tests.rs`); `a_replayed_remove_leaves_the_stamp_of_its_frame`
  (`replay_idempotence_tests.rs`);
  `a_stamped_remove_survives_sigkill_before_the_flush_and_before_the_collection`
  (`batched_replay_tests.rs`); `a_tick_forgets_the_removes_of_more_than_30_days_ago`,
  `a_key_removed_again_between_the_read_and_the_lock_is_still_remembered`,
  `no_lock_hold_forgets_more_than_1000_removed_keys` and
  `a_failed_clean_up_of_removed_keys_warns_once_and_the_tick_still_collects`
  (`durable_collect_tests.rs`).
- **Violation consequence:** a record would be read under the wrong partition or map, a scan
  would skip or repeat rows, or the write-behind overlay would place a buffered key in the wrong
  batch; a removed key would show up as a record, or be forgotten too early or never.
- **Not claimed:** that a record's engine partition and the WAL partition of its `0x20` row are
  the same number — the WAL partitions by `"{map}:{key}"`, so in general they differ (TODO-843).
  That every remove leaves a stamp: only one whose caller hands a stamp over does, and no write path
  of the server does so yet. A remove of a map without an id, a remove replaced in the write buffer
  by a later put, and every remove with `STORAGE_BACKEND=null` leave none.
  That a map is always brought under its limit: the first walk after a start drops by age and
  counts, the second applies the limit, so a server restarted more often than hourly does not
  enforce it. That the clean-up keeps up with any load: it
  reads at most 50 000 rows per tick, about 10 000 per second.
- **Discovered by:** SPEC-394b2.
- **Status:** decided, **enforced**.

### TG-ENG-005: The map registry is a bijection name ↔ id among the maps not dropped, an id is issued in the batch of the map's first record and never reissued, and `list_maps` lists the maps with a primary record ever stored and not dropped since

- **Scope:** the registry of `EngineMapDataStore` (`0x01` map by name, `0x02` map by id,
  `next_map_id`), its cache and `registry_lock`.
- **Statement:** among the maps not dropped, the registry is a bijection name ↔ id. A map's id is
  issued, from 1 upward and never reused — also not after the map is dropped — in the same engine
  batch as the map's first record or `Touch`, together with both registry rows and the new
  `next_map_id`; a failed first write leaves no registry row and no record. Two first writes of
  two new maps get distinct ids, because a write that issues an id or sets a flag re-reads the
  registry under `registry_lock` and holds it until its batch has returned. `u32::MAX` is never
  issued: when no id is left, a write that needs one fails with `map id space exhausted` and
  changes nothing. No record key carries an id the registry does not hold. A `Delete` never
  issues an id or sets a flag. The cache is filled only from rows that exist. `list_maps` returns
  every registry name whose primary flag is set, ascending, once. A tenant drop
  (`drop_tenant`, `TG-TEN-002`) removes each owned map — exactly the names `tenant_owns` selects,
  whatever their flags — in one durable engine batch per map holding its `0x01` and `0x02` rows and
  every `0x10` / `0x11` record of its id, in every partition; `next_map_id` is untouched, and the
  map's cache entry is evicted after the batch returned. After a crash: no orphan record, inverse
  registry, each map either intact or fully dropped, `list_maps` = names with a primary put in the
  recovered prefix and no drop of the map after the last such put; every registered name has a put
  in that prefix after its last drop.
- **Maintaining code:** `engine_store.rs` — `plan_registry`, `cached_row`, `read_map_id`,
  `write_records`, `list_maps`, `drop_tenant`, `owned_map_names`, `drop_map`, the `0x01` / `0x02`
  codecs and `map_id_in`.
- **Enforcing test:** `k06_redb_registry_after_any_crash_has_no_orphan_and_lists_exactly_the_recovered_maps`,
  `k07_mem_registry_after_any_crash_has_no_orphan_and_lists_exactly_the_recovered_maps` — in
  `storage/datastores/kv_crash_tests.rs`, every crash point of two fixed store workloads and 200
  seeded ones; `s05_map_ids_are_issued_from_one_and_survive_a_reopen`,
  `s06_a_failed_first_write_leaves_no_registry_entry_and_no_record`,
  `s07_two_first_writes_of_two_new_maps_get_distinct_map_ids`,
  `s08_a_map_with_only_backup_rows_is_not_listed_and_one_emptied_by_removes_stays_listed`,
  `s09_reads_of_absent_maps_grow_no_registry_cache`,
  `s26_touch_registers_a_map_without_a_record`,
  `s33_an_exhausted_map_id_space_refuses_a_new_map_and_changes_nothing`,
  `s34_the_public_codecs_read_what_the_store_wrote` — in
  `storage/datastores/engine_store_tests.rs`, each over the in-memory, redb and RocksDB
  engines (`mem`, `redb`, `rocksdb` arms);
  `ac10h_drop_removes_exactly_the_owned_maps_over_the_memory_engine`,
  `ac10h_drop_removes_exactly_the_owned_maps_over_redb`,
  `ac10h_drop_removes_exactly_the_owned_maps_over_rocksdb` and
  `ac10h_a_crash_leaves_each_map_intact_or_dropped_and_a_rerun_finishes` (`engine_store.rs`).
- **Violation consequence:** two maps would share an id and read each other's records, a record
  would be stored under an id no name resolves to, a dropped map's records would be read under a
  re-created name, or `list_maps` would differ from the redb store's.
- **Not claimed:** a crash model beyond `TG-ENG-001`'s. No operation deletes a single map: only a
  tenant drop deletes maps. Ordering a drop after every write of the dropped maps is the
  write-behind store's part (`TG-TEN-002`); this store alone has no close.
- **Discovered by:** SPEC-394b2.
- **Status:** decided, **enforced**.

### TG-ENG-006: A store opens only at a format, ack mode and keyspace set this binary knows and with no unfinished migration; a migration mark is written only in the batch of its records

- **Scope:** `EngineMapDataStore::{open, open_for_migration, read_migration_mark}` and the
  `SetMigrationMark` op of `write_records`.
- **Statement:** `open` formats an empty engine with `format = 1`, `next_map_id = 1` and
  `ack_mode = 0` (local) in one durable batch. A non-empty engine is opened only when `format` is
  1, `ack_mode` is 0, `next_map_id` is at least 1, the metadata keyspace holds no other name, no
  key lies in a reserved keyspace (`0x03..=0x0F`, `0x14..=0x1F`, `0x21..=0xFF`) and no
  `migration` row is present; anything else is refused with an error starting
  `store format: refusing to open:` and nothing is written. Only `open_for_migration` admits a
  store with a migration mark; on an empty engine it writes the format rows and the mark in one
  batch. A mark is written only through `RecordOp::SetMigrationMark`, in the one batch of its
  call's records. After a crash the migration mark is the one carried by the last recovered batch
  that carried one. The import marker `wal_watermark` (`[0x01]`) says the WAL directory's
  `.applied` sidecars were imported: `0x20` rows exist only with it (a row without the marker is
  refused at open), a malformed `0x20` key or a value that is not 8 bytes is refused, and the
  marker is written only by `import_applied_watermarks`, in the batch of the imported rows. The
  import-pending mark `wal_import_pending` (`[0x01]`) is written only in the batch that clears
  the migration mark and deleted only in the import batch; the two marks are never present
  together (both present is refused at open), and a mark holding anything but `[0x01]` is
  refused. The prune boundary `prune_boundary` (u64 BE, `TG-OR-010`) is written only by
  `raise_prune_boundary`, in a synced batch of its own, and never lowered; a value that is not
  8 bytes, 0, or the highest u64, above which no recovery epoch fits, is refused at open. A binary built before that row refuses a store that holds
  it as unknown metadata, which is wanted: it would prune without raising the boundary. A binary
  built before the removed keys (`0x13`, `TG-ENG-004`) refuses a store that holds one as a key in a
  reserved keyspace.
- **Maintaining code:** `engine_store.rs` — `read_store_metadata`, `format_rows`, `open`,
  `open_for_migration`, `read_migration_mark`, `write_records` (the `SetMigrationMark(None)` and
  `MarkWatermarksImported` arms), `import_applied_watermarks`.
- **Enforcing test:** `k06_redb_registry_after_any_crash_has_no_orphan_and_lists_exactly_the_recovered_maps`,
  `k07_mem_registry_after_any_crash_has_no_orphan_and_lists_exactly_the_recovered_maps` — in
  `storage/datastores/kv_crash_tests.rs`; `s18_a_fresh_engine_gets_format_one_and_local_ack_mode`,
  `s19_a_store_of_an_unknown_format_or_with_unknown_metadata_is_refused`,
  `s20_a_non_empty_engine_without_format_metadata_is_refused`,
  `s21_a_key_in_a_reserved_keyspace_is_refused_at_open`,
  `s29_a_store_with_a_migration_mark_is_refused_by_open_and_admitted_by_open_for_migration`,
  `s30_a_migration_mark_is_written_in_the_batch_of_its_records`,
  `s40_the_prune_boundary_is_a_durable_row_that_never_goes_down` and
  `removed_keys::{mem,rocksdb}::r09_removed_keys_open_and_0x14_is_still_refused` — in
  `storage/datastores/engine_store_tests.rs`, the `s` tests each over the in-memory, redb and RocksDB
  engines (`mem`, `redb`, `rocksdb` arms);
  `a15_the_engine_refuses_malformed_partition_metadata` and
  `a24_a_store_just_migrated_beside_a_used_wal_directory_imports_the_sidecars_once` — in
  `storage/wal/store_mode_tests.rs`.
- **Violation consequence:** a binary would serve a store of a newer format or another ack mode
  as if it were its own, or a half-finished migration as complete; a WAL would be filtered by
  rows that no import vouched for, or its sidecars imported twice.
- **Not claimed:** that only the migration issues `SetMigrationMark` — a mark set on a store from
  `open` makes the next `open` refuse (fail-closed, nothing is lost); keeping the op to the
  migration path is the migration's obligation (`TG-ENG-007`, clause 6).
- **Discovered by:** SPEC-394b2.
- **Status:** decided, **enforced**.

### TG-ENG-007: The store is a data directory in a format this binary knows; a table-per-map file is migrated once, resumably, and kept; every location that is not unambiguous is refused without side effects; while a store is open the old path holds the stub, which an older binary refuses; only the migration writes the mark

- **Scope:** `open_rocks_location_sealed` in `rocks_store.rs` (the server's store open: the
  location rules for `engine.rocksdb/`, the engine migration of `TG-ENG-008`, the stub; every
  state with `engine.rocksdb/` absent that no RocksDB row claims is delegated unchanged to the
  redb rows), `RedbDataStore::open_location` (the location rules L1–L13, the table-per-map
  migration and the stub) and `RedbDataStore::new` (the same rules with no legacy path), as called
  by the server binary's `select_datastore` before `WalWriter::open_over_store` and before the
  listener; `run_migration`.
  `D` = `TOPGUN_DATA_DIR` (or the directory derived from `TOPGUN_REDB_PATH`, or
  `./topgun-data`); `L` = `TOPGUN_REDB_PATH` (default `./topgun.redb`), the legacy path;
  `K` = `{L}.pre-migration`; the stub = a regular file at `L` of at most 16 384 bytes whose first
  21 bytes are `TOPGUN-STORE-MOVED 1\n`.
- **Statement:**
  1. *One store, a known format.* The store is the data directory `D`, holding
     `engine.rocksdb/`; a `D` holding `engine.redb` (the layout of earlier versions) is migrated
     into it once by `TG-ENG-008`, in the same start as a table-per-map migration when both are
     due. With `engine.rocksdb/` present, `D` may hold nothing but `engine.rocksdb/`,
     `engine.redb`, `engine.redb.pre-rocksdb` and the lists of indexes (`scalar_indexes.json`,
     `vector_indexes.json`, and each with `.tmp`) as regular files or symlinks to regular files;
     anything else, a directory or a dangling symlink under one of these four names included, is
     the L3 refusal
     (`store location: {D} is not a store directory, an empty directory or absent`). Every open of
     an existing store goes through `EngineMapDataStore::open` or `open_for_migration`, so a store
     of an unknown format or with an unfinished migration is never served (`TG-ENG-006`).
  2. *Migrated once, resumably, and kept.* A table-per-map file at `L` with no store in `D` is
     migrated once: its rows are copied with their value bytes verbatim, and the migration mark
     that says how far the copy got is written in the one engine batch of the copied rows, so an
     interrupted migration — at any point, any number of times — converges to the same content as
     an uninterrupted one. The copy is verified (row counts, every value byte for byte, the
     primary map set) before the legacy file is renamed to `K`, which is kept until an operator
     deletes it.
  3. *Refusal without side effects.* Every location that is not unambiguous is refused — an
     empty variable, `D` and `L` naming the same place or one inside the other, a `D` that is
     neither a store, an empty directory nor absent, **two stores** (a data-directory store and a
     table-per-map file at the old path), an empty file at `L` beside a store, a mark that cannot
     be resumed at this location, a kept `K` with no store, a stub with no store, a file at `L`
     that is not a table-per-map store, a catalog with a table that does not decode, too little
     free space. A refusal logs one error line, returns the error (the binary exits 1), and
     creates, moves and deletes nothing: `L`, `K` and the stub stay byte-identical and the sorted
     path list is unchanged. The engine directory's **key/value content** is unchanged; its
     **bytes are not claimed**, because a refusal that must read the mark opens the engine, and
     that open commits (a RocksDB refusal reads the store through a read-only engine, which
     writes no file). The logical content is the `KvEngine` key space of the store —
     every key and value of `KvSnapshot::iter(KeyRange::default())`; access to the store
     other than through its `KvEngine` (for example a raw `redb::Database` handle adding a table)
     is out of contract. Not every refusal logs an error line: the reason is always on stderr as
     `Error: store open: refusing to start: …`, but a raw I/O error in the location checks, the
     engine migration's `store engine: cannot open` / `store engine: cannot create` of its target,
     and a failed copy-batch or seal-pass write reach only stderr.
  4. *The stub.* Whenever the server holds an open store in `D` and nothing is at `L`, it writes
     the stub there, whole or not at all (a temporary file, `sync_all`, `rename`, `fsync` of the
     parent), so `L` is never observed empty or partial. This binary never migrates the stub. A
     binary built before the layout change (read for `07d009f0`, tested for `b346e277`) started
     with the same environment meets the stub, and started with `TOPGUN_REDB_PATH={D}` meets a
     directory: either way its redb refuses the open, before `WalWriter::new` and before it
     listens, so it exits non-zero, serves nothing and changes no file — neither the store nor
     the WAL. Every data-directory binary built before the RocksDB store (tested for `7692c380`)
     finds no `engine.redb` and a non-empty `D` on a migrated directory and refuses it with its
     own L3 line, exit 1, before its WAL and before it listens, changing no file.
  5. *Exclusive verification.* The migration and its verification run inside the store open,
     before the server opens its WAL or accepts any write, on the one engine handle this process
     opened (redb's exclusive lock refuses a second open of `engine.redb`; RocksDB's `LOCK`
     refuses a second open of `engine.rocksdb/`, as the open refusal `store engine: cannot open`)
     and holds from the location rules to the end of the migration, so the verification's
     snapshots see one state.
  6. *Only the migration writes the mark.* In production code the only function that constructs
     `RecordOp::SetMigrationMark` is `run_migration` in `redb.rs` (the first mark goes through
     `open_for_migration`). The engine migration writes its own mark as a raw engine row, only in
     `engine_migration.rs` (`TG-ENG-008`).
- **Maintaining code:** `storage/datastores/rocks_store.rs` — `open_rocks_location_sealed`, the
  RocksDB rows (`resolve`, `check_same_place`, `check_known_entries`, `check_legacy_path`,
  `open_present`, `open_absent`, `serve`); `storage/datastores/redb.rs` — `StoreLocation::from_env`,
  `RedbDataStore::{open_location, new}`, the row evaluation, `MovedMarker`, the migration mark
  codec, `run_migration`, `verify`, `read_legacy_catalog`; `bin/topgun_server.rs` —
  `select_datastore`. Citations are kept line-number-free on purpose, per `TG-OR-004`.
- **Enforcing test:** `m01_a_fresh_start_creates_the_data_directory_and_the_stub`,
  `m02_a_legacy_file_is_migrated_byte_for_byte_and_kept_under_the_pre_migration_name`,
  `m04_k_interrupted_migrations_end_byte_for_byte_equal_to_an_uninterrupted_one`,
  `m05_a_killed_process_resumes_from_its_mark`,
  `m08_every_refusing_row_of_the_location_table_touches_nothing`, `m09_the_same_place_rules`,
  `m11_a_store_with_a_legacy_file_beside_it_is_refused_and_touches_nothing`,
  `m12_insufficient_free_space_refuses_and_touches_nothing`,
  `m14_an_older_binary_cannot_open_the_stub_or_the_data_directory`,
  `m19_the_stub_is_never_a_migration_source`,
  `m21_a_store_with_an_empty_file_at_the_old_path_is_refused_and_touches_nothing`,
  `m22_the_migration_holds_the_engine_exclusively_until_the_store_is_open` — in
  `storage/datastores/redb_migration_tests.rs`; the RocksDB rows,
  `r_c_location_l1_l2_with_rocksdb`, `r_c_unknown_entry_beside_rocksdb_is_l3`,
  `r_c_index_lists_lie_beside_a_store_only`,
  `r_c_fresh_creates_only_rocksdb`, `r_c_redb_rows_through_the_delegation`,
  `r_c_legacy_file_migrates_twice_in_one_start`, `r_c_held_lock_is_an_open_refusal` — in
  `storage/datastores/rocks_store.rs`; an older binary on a migrated directory,
  `tests/integration-rust/engine-rollback.test.ts` (local, the `7692c380` binary,
  `ENGINE_OLD_SERVER_BINARY`). Clause 6 is checked mechanically: a program over
  `redb.rs` lists the enclosing production function of every `SetMigrationMark(` and must print
  exactly `run_migration`, and no other production file but `engine_store.rs` names the op.
  Clause 4 for a real older binary is proven by the two-binary run
  `tests/integration-rust/map-name-rollback.test.ts` (local, the `b346e277` binary,
  `FORMAT_OLD_SERVER_BINARY`): the older binary on the stub and on the data directory, after a
  clean stop and after `kill -9` of the newer one; the documented rollback and rolling forward
  again; a table-per-map file beside a store refused. It needs the older binary, so CI excludes
  it and it is run locally.
- **Violation consequence:** an older binary started on the old path initialises an empty store
  and serves empty maps; a server started with a store in `D` and a table-per-map file at `L`
  silently serves one of them and leaves the other's writes out; a refused start moves or
  deletes the operator's only copy of the data; an interrupted migration serves a partial copy;
  a mark written outside the migration makes the next open refuse a healthy store.
- **Not claimed:** an older binary pointed at the data directory's `engine.redb` itself
  (`TOPGUN_REDB_PATH={D}/engine.redb`) is not protected: it opens that file as a table-per-map
  store with no maps and serves empty maps. The bytes of `engine.redb` across a refusal. A
  rollback after a `kill -9` of the new binary. Any binary older than `07d009f0`. A tool that
  exports the new format back to tables — there is none.
- **Discovered by:** SPEC-394d (the table-per-map store moved behind `KvEngine`); the RocksDB rows
  by SPEC-409c.
- **Status:** decided, **enforced**.

### TG-ENG-008: A redb store is migrated into RocksDB once: resumable after a process kill at every point, verified, kept and never overwritten; no refusal moves, deletes or overwrites the redb files

- **Scope:** the engine migration (`engine_migration.rs` — `start`, `prepare_resume`, `resume`,
  `copy`, `verify`, `switch`) and the RocksDB rows of `rocks_store.rs` that lead to it or refuse
  it (`inspect`, `open_present`, `open_absent`), inside the store open of the server binary,
  before `WalWriter::open_over_store` and before the listener. `D` = the data directory; the
  source is `D/engine.redb`, the target `D/engine.rocksdb/`, the kept file
  `D/engine.redb.pre-rocksdb`.
- **Statement:**
  1. *A raw copy.* Every key of the source's `KvEngine` key space — records, map registry,
     metadata, keyring, watermark rows — is copied to the target byte for byte, in key order, in
     batches of at most 10 000 rows or 8 MiB of values; sealed values stay sealed (their AAD
     binds map, key and space, not the engine). No store is built over the target until the
     migration is finished. The source is opened over a read-only overlay and never written.
  2. *The mark only in the batch of its rows.* Every copy batch is one synced raw engine write
     that also carries the mark naming its last key, so after a crash the mark never names a key
     whose row is absent. The `verified` mark is one synced batch of its own, written only after
     the verification (row and byte counts, every value byte for byte against the source)
     passed.
  3. *Kept, never overwritten.* After `verified`, `engine.redb` is renamed to
     `engine.redb.pre-rocksdb` and `D` fsynced, checked right before the rename so that a kept
     file present then refuses the start (`store engine: both {r} and {k} hold something; …`)
     instead of being replaced; then the mark is cleared alone by a raw synced batch, and the
     served store is a fresh `open_sealed` over the target, which runs any seal or unseal pass
     to its end (`TG-ENC-004`).
  4. *Resumable at every kill point.* A start killed at any point after the first copy batch's
     write returned resumes from the durable mark at the next start (`store engine: resuming
     after {key}` in `copying`, `store engine: resuming at the verification` at `verified`) and
     ends with the same content as an uninterrupted migration. A start killed earlier — inside
     the create, or while the first batch's record is being appended to the engine log, which
     leaves `CURRENT` and a log whose only record is torn — leaves a target with no row and no
     mark, which clause 5 removes; the next start migrates anew, to the same content. Every check
     of a resume runs before the writable open of the target, so a refused resume leaves the
     target as it was.
  5. *An interrupted create without a row is removed and restarted.* A target that holds no
     row is removed with one `WARN` (`store engine: removing {dir}: it holds no row …`) and the
     rows are evaluated again: without `CURRENT`, one with no `*.sst` and every `*.log` empty;
     with `CURRENT`, one with no `*.sst` whose read-only open — which replays the engine log and
     stops at a torn record — shows no mark and no key. A target with engine data but no
     `CURRENT` is refused (`… holds engine data but no CURRENT; …`), a target with an `*.sst` but
     no visible key or mark beside `engine.redb` is refused as two stores, and an error while
     inspecting it refuses (`store engine: cannot inspect …; nothing was changed`), never read as
     "no row". No served store reads as holding no key: its open writes the format rows in its
     first synced batch, and nothing deletes them; the one exception is a served store whose rows
     are all still only in its engine log and whose first record was later corrupted from
     outside: it is removed (and, with an `engine.redb` planted beside it, migrated over);
     RocksDB's own recovery would discard those rows as well. The removal holds no `LOCK`: the contract is one server
     process per data directory, and a second start on the same directory can remove the
     running process's target until its first copy batch is wholly written (not claimed, below).
  6. *Refusals never move, delete or overwrite the redb files.* Too little free space
     (`1.5 × the size of engine.redb + 64 MiB`, less what the target holds on a resume), two stores
     (`engine.rocksdb/` with rows and no mark beside `engine.redb`), a kept file with no store, a
     mark that cannot be read, a resume whose source is gone, a source that carries an unfinished
     table-per-map migration, a source another handle holds open, a verification difference —
     each exits 1, and none moves, deletes or overwrites `engine.redb` or
     `engine.redb.pre-rocksdb`. With `engine.rocksdb/` holding rows (`open_present`) every check
     runs before the target's writable open and the source is only read; a kept file with no store,
     and too little free space when `engine.redb` is already there, are refused before any open; these change nothing. Every other start
     reaches the migration's refusals only after `open_absent` has removed a row-less target
     (clause 5) and opened `engine.redb` writable (`RedbDataStore::open_location_sealed`): its
     records are unchanged — or sealed, by the seal pass of that open, when encryption was just
     turned on — but its bytes may change, and a table-per-map file at `L` has been migrated into
     it. A verification difference, and a kept file found right before the rename (clause 3), leave
     the created and filled target, refused until it is moved away.
- **Maintaining code:** `storage/datastores/engine_migration.rs` — `start`, `prepare_resume`,
  `resume`, `copy_verify_switch`, `copy`, `write_mark`, `verify`, `switch`, `check_free_space`,
  `Source::open` (the read-only overlay); `storage/datastores/rocks_store.rs` — `inspect`,
  `open_present`, `open_absent`, `serve`.
- **Enforcing test:** `r_c_copy_resumes_after_a_kill_at_every_engine_write`,
  `r_c_mark_round_trips_and_refuses_garbage`, `r_c_source_held_open_is_refused`,
  `r_c_source_is_never_written` — in `engine_migration.rs`; `r_c_redb_store_migrates`,
  `r_c_mark_is_in_the_batch_of_its_rows`, `r_c_verification_catches_a_changed_byte`,
  `r_c_switch_never_renames_over_a_kept_file`, `r_c_two_stores_refused`,
  `r_c_two_stores_with_an_sst_and_no_mark_refused_not_removed`,
  `r_c_engine_data_without_current_is_refused`,
  `r_c_uninspectable_directory_is_refused_not_removed`, `r_c_kept_only_refused`,
  `r_c_redb_pair_refused_by_the_rocksdb_classifier`,
  `r_c_kill_inside_the_first_batch_is_removed_and_migrated_anew` (the first batch's engine-log
  record cut at every log-block boundary and inside its header: removed and migrated anew; the
  whole record: resumed; a torn first record with no `engine.redb`: removed and created fresh),
  `r_c_free_space_refusal_changes_nothing`,
  `r_c_resume_free_space_refusal_changes_nothing`, `r_c_resume_without_the_source_changes_nothing`,
  `r_c_resume_does_not_seal_the_source`, `r_c_mark_read_writes_no_engine_file`,
  `r_c_sealed_values_and_keyring_survive`, `r_c_migrated_store_with_watermark_opens_and_reopens`
  — in `rocks_store.rs`. Out of process, on the release binary against a `7692c380` build:
  `tests/integration-rust/engine-upgrade.test.ts` (LWW, OR and sealed records, a TTL record and a
  deleted tenant served after the migration; no second migration at the next start),
  `engine-migration-resume.test.ts` (`kill -9` inside the first batch's write, removed with the
  `WARN` and migrated anew; during the copy, after `verified` and after the rename, each resumed;
  each to the content of an uninterrupted run; the state a kill before the first batch leaves — a
  target without `CURRENT` — staged, and removed with the `WARN`),
  `engine-rollback.test.ts` (the documented rollback, and an older binary refusing the migrated
  directory) — local, opt-in.
- **Violation consequence:** a partly copied store served as complete; the only copy of the data
  moved, deleted or overwritten by a refused start; an operator's kept file replaced by the
  rename; a resume that skips rows.
- **Kill points covered.** The in-process crash target aborts after engine writes; the first
  batch's write is also cut inside its engine-log record, as prefixes of the bytes a `kill -9`
  leaves (RocksDB appends the record and keeps no recycled log), and out of process a `kill -9`
  is aimed at that write.
- **Not claimed:** a power loss during the migration (process-crash model only, `TG-ENG-001`);
  two server processes on one data directory (a second start can remove the running process's
  target until its first copy batch is wholly written); the bytes of the target across a refusal that
  opens it read-only (no file is written, `r_c_mark_read_writes_no_engine_file`); a tool that
  exports RocksDB back to redb — there is none, and the way back is the kept file.
- **Discovered by:** SPEC-409c; the first-batch gap by SPEC-409f, closed by SPEC-410.
- **Status:** decided, **enforced**.

### TG-ENC-001: Plaintext DEKs never leave process memory; the `keyring` row is their only persistent form, its key ids are never reused, and the row is never deleted

- **Scope:** encryption at rest (`TOPGUN_ENCRYPTION_AT_REST`) — the data keys (DEKs) that seal record
  values and WAL frames, and the `keyring` metadata row (`0x00 ‖ "keyring"`) of the data directory.
- **Statement:** plaintext DEKs never leave process memory (they are zeroized on drop, never
  written, logged or sent); the `keyring` row is the only persistent form of a DEK, wrapped
  (XChaCha20-Poly1305) under the master key (KEK) named by the row's fingerprint; key ids start at
  1, `next_key_id` only grows, so an id is never reused; and once a store has had encryption on,
  the row is never deleted — a disable only moves every key to `decrypt_only`, so sealed WAL
  segments and an interrupted unseal pass stay readable and an older binary keeps refusing the
  store.
- **Maintaining code:** `storage/sealing.rs` — `KeyringRow::decode` (strict checks), `Keyring`
  (`with_new_active`, `disabled`, `rewrapped`), `FileKeyProvider::load` (the key file's buffer
  zeroized); `engine_store.rs` `open_sealed` (the one batch that writes the row).
- **Enforcing test:** `ac12_disable_with_sealed_frames_on_disk` (`wal/mod.rs`; a disable keeps the
  row with every key `decrypt_only`, a re-enable issues id 2, never 1 again),
  `the_keyring_row_round_trips_and_its_strict_checks_refuse`, `a_wrap_opens_only_under_its_own_id_and_kek`
  (`sealing.rs`), `a_stolen_engine_file_holds_no_marker_and_opens_only_with_its_key` (`engine_store.rs`).
- **Violation consequence:** a DEK on disk in plaintext would make every sealed value readable from
  a stolen copy; a reused key id or a deleted row would leave sealed segments or values that no key
  opens, or let an older binary open a store it cannot read.
- **Not claimed:** retiring a `decrypt_only` key once nothing references it (TODO-883); per-tenant
  keys and crypto-erase (TODO-885).
- **Discovered by:** SPEC-399 (TODO-861), parts 399b and 399c.
- **Status:** decided, **enforced**. Shown red on one-change mutants: the keyring row deleted by
  the unseal pass (`ac12_…`).

### TG-ENC-002: A sealed value opens only under its own engine key and envelope header

- **Scope:** record values of the primary (`0x10`) and backup (`0x11`) spaces at the `KvEngine`
  boundary, sealed while the keyring has an active key.
- **Statement:** a sealed value (`0xC1 ‖ version ‖ cipher ‖ key id ‖ nonce ‖ ciphertext ‖ tag`, 47
  bytes over the plaintext, a fresh random nonce per seal) is authenticated with the row's full
  engine key and the envelope header as associated data. Any changed byte, or the same bytes under
  another space, partition, map id or key, fails authentication and is refused — returned to the
  caller as an error, never returned as a value and never skipped by a scan, `visit_records` or
  `enumerate_leaves`. The error names the map id and partition, never the key.
- **Maintaining code:** `storage/sealing.rs` `Keyring::seal_value`, `open_value`;
  `engine_store.rs` `write_records` (the one place a value is sealed) and every read of a `0x10` /
  `0x11` value through `open_record`.
- **Enforcing test:** `flipping_any_byte_of_a_sealed_value_is_refused`,
  `a_sealed_value_moved_to_another_row_fails_authentication`,
  `a_thousand_seals_of_one_value_never_repeat_a_nonce` (`sealing.rs`);
  `a_stolen_engine_file_holds_no_marker_and_opens_only_with_its_key` (`engine_store.rs`);
  `s39_a_transplanted_sealed_value_fails_authentication` (`engine_store_tests.rs`, every engine).
- **Violation consequence:** a value copied to another key or map by someone with write access to
  the data directory would be served as genuine, or a damaged value would be returned or silently
  skipped.
- **Not claimed:** record keys and map names are plaintext; a plain (non-`0xC1`) value is accepted in
  every state, so planting one, or replacing a sealed value by an older sealed value of the same
  key, is outside the threat model.
- **Discovered by:** SPEC-399 (TODO-861), part 399b.
- **Status:** decided, **enforced**. Shown red on one-change mutants: a nonce reused across seals
  (`a_thousand_seals_…`), associated data without the map id (the `a_transplanted_…` tests, now
  `s39_…` on every engine).

### TG-ENC-003: A segment's header is durable before its first frame is acknowledged; header and filename agree; a frame that fails authentication with an intact CRC is corruption, not a torn tail

- **Scope:** every WAL segment this binary creates (format v3, a 57-byte `TGWS` header, one
  node-wide stream `stream-{n:016}.log`), every v2 segment (a 61-byte header, per partition) it
  still reads, and every production reader of segment frames (`unapplied`, the sequence seed,
  recovery, collection, the `finish(true)` directory read).
- **Statement:** a stream segment is written as `{name}.tmp`; the syncer fsyncs its header, renames
  it into place and fsyncs the WAL directory, and no frame in it is acknowledged before that is
  done (`TG-WAL-014`); a `.tmp` a crash left is never read and is deleted by the next open before
  recovery. The header's stream sequence equals the filename's (for v2: its partition and first
  sequence); a mismatch, a bad header CRC or an unknown header version, layout, payload schema or
  cipher is a refusal naming the file. A frame whose CRC is intact but
  whose authentication fails — on any frame, the last frame of the last segment included — is
  corruption and refuses the start naming file and offset; only a CRC or length failure at the end
  of the last segment is a torn tail. A sealed segment whose key id is not in the keyring is a
  refusal naming the segment.
- **Maintaining code:** `storage/wal/segment.rs` `SegmentHeader` and the stream header;
  `storage/wal/log_writer.rs` the syncer's open of a new segment (header fsync, rename, directory
  fsync, then publication); `storage/wal/format.rs` `decode_segment_with`, `frame_aad`;
  `storage/wal/mod.rs` `decode_segment_keyed`, `entries_or_refuse`.
- **Enforcing test:** `r_e_rotation_never_waits_on_fsync`,
  `r_e_rotation_crash_image_recovers_the_old_segment_newest` (`wal/log_writer.rs`);
  `r_b_stream_header_round_trips_and_refuses_unknown_fields_by_name`,
  `r_b_inspect_reads_every_layout` (`wal/segment.rs`);
  `r_b_malformed_stream_frames_and_names_are_refused`, `r_b_torn_tail_only_on_newest_segment`,
  `r_b_a_frame_off_its_location_is_refused_as_changed` (`wal/mod.rs`);
  `c06_a_crash_before_the_rename_of_a_created_segment_leaves_an_openable_directory`,
  `c08_the_header_aware_decoder_and_the_refusals_behind_the_header`,
  `c11_short_segment_files_by_position` (`wal/store_mode_tests.rs`);
  `ac10_a_changed_sealed_frame_is_refused_and_a_torn_one_tolerated` (`wal/mod.rs`);
  `ac2_a_sealed_frame_opens_only_at_its_index_under_its_segment_key` (`sealing.rs`).
- **Violation consequence:** a frame appended before its header is durable could be read under a
  header a crash replaced; a changed frame on the last segment would be dropped as a torn tail and
  its write silently lost or replaced.
- **Discovered by:** SPEC-399 (TODO-861), parts 399a and 399c.
- **Status:** decided, **enforced**. Shown red on one-change mutants, on v2: the header written
  after the first frame (a `c05_…` test of that era, since replaced by the stream), an
  authentication failure classified as a torn tail (`ac10_…`).

### TG-ENC-004: The seal and unseal pass is resumable and convergent

- **Scope:** the pass that rewrites every stored value after encryption is turned on (seal) or off
  (unseal), driven by the `seal_pass` metadata row; it runs at start, before WAL recovery and before
  the server accepts a connection.
- **Statement:** rows up to the durable cursor are in the target form; the cursor is written only in
  the batch of the rows it covers (`sync = true`); a crash at any point resumes from the durable
  cursor, and the end state does not depend on where crashes happened. Every `keyring` / `seal_pass`
  row this binary does not produce — an unknown keyring version, key id 0 or a repeated id, more than
  one active key, `next_key_id` not above the largest id, a `seal_pass` without a keyring, with an
  unknown direction, a seal pass with no active key, an unseal pass with one, or a cursor outside the
  record spaces — is refused at open with nothing written.
- **Maintaining code:** `engine_store.rs` `open_sealed` (the batch that starts a pass),
  `seal_pass_with`, `check_sealing_rows`; `rocks_store.rs` `serve` — every RocksDB serving path
  (a fresh store, an existing one, the end of an engine migration and of a resumed one) ends
  there and runs any pass to its end before the store is returned, so before WAL recovery and
  before the listener; a resumed engine migration does not seal its source (`TG-ENG-008`);
  `redb.rs` `open_location_sealed` (runs the pass after the marker file is written).
- **Enforcing test:** `the_seal_pass_resumes_to_the_same_end_after_a_crash_over_redb`,
  `rocks_store.rs::r_c_seal_pass_runs_on_rocksdb`, `r_c_resume_does_not_seal_the_source`,
  `r_c_sealed_values_and_keyring_survive`,
  `the_seal_pass_resumes_to_the_same_end_after_a_crash_over_the_reference_engine`,
  `a_planted_keyring_or_seal_pass_row_is_refused_at_open` (`engine_store.rs`),
  `the_seal_pass_row_round_trips_and_refuses_an_unknown_direction` (`sealing.rs`).
- **Violation consequence:** a crash during a pass would leave values the cursor counts as sealed in
  plaintext, or a resume would skip rows.
- **Not claimed:** over redb the crash model of the tests is "drop every unsynced write". A crash while
  redb grows its file is covered by TG-ENG-001 for this build, not by these tests. On RocksDB the
  pass's resumability rests on the engine's process-crash model (`TG-ENG-001`): no test crashes a
  seal pass over RocksDB, and a power loss is not claimed.
- **Discovered by:** SPEC-399 (TODO-861), part 399b.
- **Status:** decided, **enforced**. Shown red on one-change mutants: the cursor batch written before
  the rows it covers (both `the_seal_pass_resumes_…` tests).

### TG-ENC-005: No (segment key, nonce) pair is ever used for two different plaintexts

- **Scope:** sealed WAL frames (cipher 1) of the node-wide stream and of the v2 segments still
  read: the segment key is HKDF-SHA256 of the DEK, the header's random salt and the header; the
  nonce of a frame is its index in the segment; the AAD of a stream frame is its first 9 bytes
  and the partition and sequence it carries, so a sealed frame opens only at its own partition
  and sequence.
- **Statement:** a process appends only to segment files it created in this process — every
  start begins a new stream segment, and a segment of an earlier process or layout is only read;
  every created segment has a fresh random salt; the one writer thread owns the active segment and
  its next-index counter, and takes a frame's index after its payload has encoded and passed the
  size check, so an index is never handed out twice; and no frame is rewritten in place
  (collection unlinks whole files).
- **Maintaining code:** `storage/wal/log_writer.rs` the writer (the active segment, its next
  frame index, rotation into a new segment with a fresh salt); `storage/wal/format.rs`
  `frame_aad`; `storage/wal/mod.rs` `append`; `storage/sealing.rs` `SegmentKey::seal_frame`.
- **Enforcing test:** `r_b_sealed_frame_bound_to_partition_and_sequence` (`wal/mod.rs`: a sealed
  v3 frame whose partition or sequence is changed, the CRC recomputed, fails authentication and
  recovery refuses, naming file and offset), `ac8_concurrent_sealed_appends_seal_each_index_once`,
  `ac8_a_cut_sealed_segment_is_never_appended_to`,
  `an_oversized_sealed_entry_is_refused_before_its_index_is_taken`,
  `ac12b_finish_keeps_a_sealed_segment_above_the_watermark` (`wal/mod.rs`);
  `c01_concurrent_appends_to_one_partition_take_each_frame_index_once_in_order`,
  `c03_a_cut_segment_is_never_appended_to_and_no_frame_index_repeats` (`wal/store_mode_tests.rs`);
  `ac3_two_headers_for_one_name_have_different_salts_and_keys` (`sealing.rs`).
- **Violation consequence:** two plaintexts sealed under one key and nonce leak their XOR and let
  the authentication key be recovered, so an attacker who reads the WAL directory could read and
  forge frames.
- **Discovered by:** SPEC-399 (TODO-861), parts 399a and 399c.
- **Status:** decided, **enforced**. Shown red on one-change mutants, on the per-partition v2
  writer before the stream: the reopen-for-append branch restored, the frame sealed before the
  append lock, the open mutex removed (the `ac8_…` tests of that era), and the `finish` directory
  read made keyless (`ac12b_…`).

### TG-ENC-006: A node whose store holds a keyring starts serving only after every DEK is unwrapped; otherwise it exits 1 before the WAL opens, with no record, metadata or WAL write by the refusal

- **Scope:** the start of the server binary over a data directory; `EngineMapDataStore::open_sealed`
  and the plain `open`.
- **Statement:** when the store holds a `keyring` row, or `TOPGUN_ENCRYPTION_AT_REST=on`, the
  configured master key must unwrap every DEK before the WAL opens. A key file that is missing,
  unreadable, malformed or readable by group or others, a key with another fingerprint, or a wrap
  that does not authenticate logs one `ERROR` line beginning `encryption: refusing to start:` and
  the process exits 1 before the WAL opens and before it accepts a connection; the refusal writes no
  record row, metadata row or WAL file. The plain `open` refuses a store with a keyring, so no other
  path reads sealed values without keys.
- **Maintaining code:** `bin/topgun_server.rs` `encryption_config`, `load_encryption`,
  `select_datastore`; `engine_store.rs` `open_sealed`, `unwrap_keyring`, `key_refusal`, `open`.
- **Enforcing test:** `a_stolen_engine_file_holds_no_marker_and_opens_only_with_its_key`
  (`engine_store.rs`),
  `s37_a_sealed_store_opens_only_under_its_master_key_and_a_refusal_writes_nothing` (every
  engine) and `a_stolen_rocksdb_directory_holds_no_marker_written_under_encryption`
  (`engine_store_tests.rs`),
  `the_file_provider_reads_64_hex_characters_and_refuses_everything_else` (`sealing.rs`),
  `the_encryption_variables_refuse_every_value_they_do_not_name` (`bin/topgun_server.rs`); at the
  process, `tests/integration-rust/encryption-at-rest.test.ts` (exit 1, the line, no WAL file, no
  HTTP answer).
- **Violation consequence:** a node without its key would serve errors for every sealed value, or
  write into a store it cannot read back.
- **Discovered by:** SPEC-399 (TODO-861), part 399b.
- **Status:** decided, **enforced**.

### TG-ENC-007: Master-key rotation rewrites only the `keyring` row

- **Scope:** a start with `TOPGUN_MASTER_KEY_FILE` = the new KEK and `TOPGUN_MASTER_KEY_PREVIOUS_FILE`
  = the KEK whose fingerprint the keyring names.
- **Statement:** every DEK is unwrapped with the previous KEK, wrapped again with the new one (fresh
  wrap nonces), and the `keyring` row is replaced in one durable batch before the WAL opens; no
  value, no other row and no WAL segment is rewritten. When the fingerprint already matches the new
  key, the previous key is ignored.
- **Maintaining code:** `engine_store.rs` `unwrap_keyring`; `storage/sealing.rs` `Keyring::rewrapped`.
- **Enforcing test:** `s38_a_master_key_rotation_rewrites_only_the_keyring_row`
  (`engine_store_tests.rs`, every engine),
  `a_rewrapped_keyring_opens_under_the_new_kek_only` (`sealing.rs`); at the process,
  `tests/integration-rust/encryption-at-rest.test.ts` (rotation, and a backup restored after it).
- **Violation consequence:** a rotation that rewrote values or segments would take time proportional
  to the data and could leave a store half under each key after a crash.
- **Discovered by:** SPEC-399 (TODO-861), part 399b.
- **Status:** decided, **enforced**.

---

### TG-READ-001: A whole-map read sees every stored record, not only the resident ones

- **Scope:** `RecordStoreFactory::scan_merged` / `scan_merged_batches` and their callers: the
  full-text index population, and hybrid `exact` (request and live re-evaluation). The scan of a query,
  `QUERY_SUB` and with it HTTP `/sync`, merges stored and resident rows by the same rule in
  `dag/processors.rs` (`ScanProcessor`); it does not look at OR slots, and of the statement the merge of
  LWW rows, the live rows and the failed scan hold for it.
- **Statement:** the read takes a snapshot of the resident records, then streams the data store's
  `scan_values` / `scan_values_batched` to the end. A scanned row of a resident key is skipped when
  both copies are `Lww` and the scanned timestamp is `<=` the resident one, or when either copy is
  not `Lww` (a resident OR slot is authoritative); otherwise the scanned row is emitted and the
  resident copy dropped; the residents left are emitted after the scan. Each key is emitted at
  most once, and exactly once if it is resident or emitted by the scan. The read writes nothing
  into any record store or engine (no hydration, no `get`; every store's `size()` is unchanged). A
  key whose last write is a delete is not emitted: the engine remove takes it out of the resident
  set and the write-behind scan overlay emits no staged delete (`TG-WB-008`, clause 4). A scan
  error fails the whole read (an error for search and hybrid, `QUERY_FAILED` for a query, one-shot
  and live), never a partial or resident-only answer. A full-text population records the map "populated"
  only after a swap whose scan no write overlapped: it clears the map's `needs_population` flag
  and reads the map's write generation before the resident snapshot, every non-backup observer
  callback bumps that generation, and an unchanged generation after the swap is the condition.
  While a population runs, the batch processor logs what it applies to the old index (the last
  operation per key, and a clear), and that population applies its log to the new index, a long one
  in part before the swap and the rest at it, before installing it, so a write indexed during the
  population is in the new index; a population that ends without a swap leaves no log
  (`TG-LIVE-002`). A refill (`TG-SRCH-003` (e)) is a population that leaves the record "populated" and
  the `needs_population` flag as they are.
  The read emits live rows only: after the merge decision, a row whose TTL has run out at the
  read's `now` (`factory.now_ms()`, read once per scan) is dropped, so an expired resident still
  shadows an older stored row and neither is emitted (TG-TTL-001).
  "Stored" means stored by the map: for a map that resolves ephemeral (`TG-EPH-001`) the read emits
  the resident records only and calls no backend, so rows a backend holds under that name are
  deliberately not emitted.
- **Precondition:** a key's HLC timestamps rise in write order (server-stamped writes).
- **Stated limits:** an unsanitized write of a trusted origin, or a client write after a restart with
  the wall clock set back, until the clock passes the stored stamps, with a lower timestamp than the stored
  row loses to that row between its engine put and its staging. Each data-store batch is its own
  snapshot, so there is no point-in-time read. A search that joins a population may miss a write
  acknowledged before it; that population then does not record "populated". `Clear` / `reset`
  issued before a population reads its generation are not covered (no production caller).
- **Maintaining code:** `storage/factory.rs` — `scan_merged`, `scan_merged_batches`;
  `storage/datastores/write_behind.rs` — the scan overlay; `dag/processors.rs` — `ScanProcessor`; `service/domain/search/mod.rs` —
  `SearchShared`, `PopState`, the population task and the observer's generation bump.
- **Enforcing test:** `scan_merged_a_newer_resident_lww_value_wins`, `scan_merged_a_strictly_newer_stored_row_wins`,
  `scan_merged_equal_timestamps_keep_the_resident_copy`, `scan_merged_emits_resident_only_and_stored_only_keys_once`,
  `scan_merged_skips_a_staged_delete_over_a_stored_row`, `scan_merged_leaves_engine_residency_unchanged`,
  `scan_merged_over_a_null_store_emits_residents_and_calls_nothing`, `scan_merged_fails_on_a_failing_resumed_batch`,
  `scan_merged_a_resident_or_slot_wins_over_the_stored_one`, `scan_merged_hides_expired_non_resident`,
  `scan_merged_expired_resident_still_shadows_stored`,
  `scan_merged_expired_tombstone_does_not_resurrect_stored` (`storage/factory.rs`, AC8);
  `a_query_over_a_store_that_cannot_be_scanned_is_an_error` (`service/domain/query.rs`);
  `tg_eph_001_merged_scan_emits_residents_only` (`storage/factory.rs`);
  `tg_read_001_population_survives_a_dropped_search`,
  `tg_read_001_a_skipped_write_during_population_blocks_populated`,
  `tg_read_001_an_enqueued_write_during_population_blocks_populated` (`search/mod.rs`, AC18); also
  `tg_read_001_exact_returns_a_stored_key_the_index_misses` (`search/hybrid.rs`) and, in
  `search/mod.rs`, `tg_read_001_notifier_scans_each_dirty_map_once_per_pass`,
  `tg_read_001_a_failed_population_answers_errors_and_registers_nothing`,
  `tg_read_001_a_panicked_population_releases_the_map`,
  `tg_read_001_an_indexer_panic_after_the_last_batch_swaps_nothing`,
  `tg_read_001_notifier_passes_run_no_population`,
  `live_search_population_during_subscribe_keeps_writes_indexed_meanwhile`.
- **Integration tests:** `tests/integration-rust/stored-read-paths.test.ts`, whose `/sync` reads
  are the query scan beside these paths —
  `AC2: SEARCH finds stored records`,
  `AC3: hybrid exact, fullText and includeValue see stored records despite the index`,
  `AC4(a): a key removed before the restart appears in no read path`,
  `AC4(b): deleting a non-resident key after the restart removes it from search and /sync`,
  `AC5: after eviction /sync, SEARCH and hybrid exact still return every record`.
- **Violation consequence:** after a restart or eviction, full-text search or hybrid
  `exact` silently omit stored records, or a search answers from an index that a concurrent write
  left incomplete.
- **Discovered by:** SPEC-398b2 (TODO-897); fixed by SPEC-401a.
- **Status:** decided, **enforced**.

### TG-IDX-001: A scalar index holds exactly one entry per stored LWW record of its map, under its current value

- **Scope:** the scalar indexes `HashIndex`, `NavigableIndex` and `InvertedIndex`
  (`service/domain/index/`) and `IndexMutationObserver`, which feeds them from the record store's
  observer callbacks. Vector indexes: see TG-VEC-001.
- **Statement:** once the startup rebuild or backfill reports `done`, and with no write in flight, every key with a stored or resident `Lww` value has exactly one reverse entry,
  holding the attribute value of its current value, and the index's buckets hold the key under
  exactly that value. Eviction removes no entry. A delete removes the key's entry, resident or not.
  Rewriting an evicted key replaces its entry. Every consumer still verifies candidates against the
  record, as `index_aware_evaluate` does.
- **Mechanism:** each scalar index keeps a reverse map `key → indexed attribute value` (the result
  of its own `AttributeExtractor::extract`, `Nil` for a record without the attribute). `insert`
  replaces the key's entry, `insert_if_absent` inserts only when the key has none, `update` and
  `remove` use the reverse entry and ignore the passed old value, `remove_key` removes by key, and
  `clear` clears both. Each of them reads the reverse entry, changes the buckets and writes the
  reverse entry inside one per-index mutation lock (the `RwLock` write guard of `NavigableIndex`,
  a `parking_lot::Mutex` around the reverse map of `HashIndex` and `InvertedIndex`); readers do not
  take it. The observer's `on_evict` does nothing, `on_put` / `on_update` / `on_replication_put`
  replace, `on_load` calls `insert_if_absent`, and `on_remove` / `on_remove_key` remove the key's
  entry. The lock does not rely on `TG-KEY-001`, which does not cover `on_load` and `on_evict`.
  The startup rebuild and the `create_index` backfill share `backfill_scalar_index`
  (`scalar_rebuild.rs`): it reads the map through `RecordStoreFactory::scan_merged`
  (`TG-READ-001`), stored and resident records alike, gives every `Lww` row to the index with
  `insert_if_absent`, and sets `done` only when the scan completes. The observer resolves the map's
  registry at each event, so an index created on a map with live stores receives every later
  mutation; `create_observer` registers no map.
- **Not claimed:**
  - a delete that runs before a concurrent backfill reaches its key can leave one stale entry for
    the deleted key;
  - after a failed rebuild or backfill scan (`done == false`, one `ERROR` line) the index is partial
    and holds only the rows visited before the error, until the next restart or `create_index`;
  - a load that races a delete can leave one stale entry for good: `get` takes no writer
    (`TG-KEY-002`), so a load that read the row before the delete was staged can run `on_load`'s
    `insert_if_absent` after the delete's `remove_key`, and nothing removes that entry later;
  - lookups are not atomic with respect to a concurrent mutation of the same key (pre-existing);
  - `entry_count` counts `(value, key)` pairs, so an array attribute counts once per element;
  - vector indexes: see TG-VEC-001;
  - index memory (O(map), outside `TOPGUN_MAX_RAM_MB`).
- **Maintaining code:** `service/domain/index/mod.rs` — the `Index` contract; `hash_index.rs`,
  `navigable_index.rs`, `inverted_index.rs` — the reverse entry and its lock;
  `mutation_observer.rs` — `IndexMutationObserver`, `IndexObserverFactory`; `storage/factory.rs` —
  the `ObserverFactory` contract.
- **Enforcing test:** `on_evict_keeps_index_entries`, `tg_idx_001_rewrite_after_evict_replaces_the_entry`, `tg_idx_001_on_load_keeps_a_newer_put`, `tg_idx_001_on_remove_key_removes_from_every_index`, `tg_idx_001_create_index_on_existing_store_indexes_later_writes`, `tg_idx_001_overwrite_after_backfill_on_existing_store_replaces_entry`, `tg_idx_001_clear_reset_destroy_on_store_created_before_registry_empty_the_index` (`mutation_observer.rs`); `backfill_keeps_a_newer_entry_and_skips_non_lww_rows`, `a_failed_scan_leaves_done_false_and_the_next_descriptor_runs`, `tg_idx_001_create_index_racing_writes_leaves_current_entries` (`scalar_rebuild.rs`);
  per scalar index type (`hash_index.rs`, `navigable_index.rs`, `inverted_index.rs`): `tg_idx_001_insert_replaces_the_key_entry`, `tg_idx_001_remove_key_removes_without_old_value`,
  `tg_idx_001_insert_if_absent_keeps_the_existing_entry`, `tg_idx_001_concurrent_replacements_leave_one_entry`, `tg_idx_001_update_and_remove_ignore_a_stale_old_value`,
  `tg_idx_001_clear_clears_the_reverse_entries`.
- **Integration tests:** `tests/integration-rust/stored-read-paths.test.ts` —
  `AC14: the scalar index keeps every evicted key`,
  `AC22: rewriting evicted keys replaces their index entries`,
  `AC12: the index restored at start holds every stored record`,
  `AC13: create_index after a restart backfills every stored record`,
  `AC-898: create_index on a map with live stores indexes later writes and deletes`.
- **Violation consequence:** a scalar index drops the keys of evicted records, or keeps a second
  entry for a rewritten key under its old value, so a consumer that trusts the index as a candidate
  set misses matching records or carries stale ones.
- **Discovered by:** SPEC-398b2 (TODO-897); parts SPEC-401b1 and SPEC-401b2.
- **Status:** decided.

### TG-VEC-001: A vector index holds at most one entry per stored LWW record of its map, under the record's current vector, and vector search returns only records visible at `now`

- **Scope:** `VectorIndex` (`service/domain/index/vector_index.rs`), fed by `IndexMutationObserver`
  and filled at start by `vector_index::rebuild_from_store`; `VECTOR_SEARCH`
  (`QueryService::handle_vector_search`) and the `semantic` leg of hybrid search.
- **Statement:** once the startup rebuild reports `done`, and with no write in flight, every key
  whose stored or resident `Lww` value has a decodable vector of the index's dimension has exactly
  one entry, under that vector, and no other key has one: a key whose current value has no such
  vector has no entry, keys that share a vector are separate entries and graph nodes, and a delete
  removes the key's entry whether or not the key is resident. `VECTOR_SEARCH` returns a candidate
  only after reading the key through the merged point read and finding it visible at `now`
  (TG-TTL-001), so a deleted or expired record is never returned, resident or not.
- **Mechanism:** a key has an entry when it is in `pending_snapshot`, or in `key_to_id` and not in
  `pending_removed`. `insert` replaces the key's entry (a value without a decodable vector removes
  an existing entry and is a no-op for a key without one), `insert_if_absent` inserts only when the
  key has no entry, `remove` and `remove_key` remove by key, and each runs its entry check and its
  snapshot / mark / queue changes in one hold of the `pending` mutex; the vector is decoded before
  the mutex is taken. `commit_pending` drains the queue under `pending`, applies it to the graph
  under the HNSW write lock while every drained key keeps its snapshot entry or removal mark, and
  then, under `pending` again, clears those marks only for drained keys with no newer queued
  mutation, so a mutation queued during a commit keeps its mark until it is itself committed. Lock
  order: `pending` and the HNSW lock are never held together; the `DashMap`/`DashSet` shards and
  `next_id` are leaves; `search_nearest` never takes `pending`. Precondition: calls of
  `commit_pending` are serialized and `clear` does not run during a commit; in production the only
  commit is the startup rebuild, before `set_ready()`. The rebuild reads every map that has a
  vector index (descriptor indexes and the `_embedding` indexes of `TOPGUN_VECTOR_MAPS`) through
  `RecordStoreFactory::scan_merged` (`TG-READ-001`), which emits each key at most once, as its
  newest live version, and gives each `Lww` row to every vector index of the map with
  `insert_if_absent`. `VECTOR_SEARCH` sorts the `4k` candidates the index returns by score and
  point-reads them in that order through `search::read_visible` until `k` are visible and pass the
  `filter`.
- **Not claimed:**
  - `dedupEnabled` (admin API) and `dedup_enabled` (descriptor) are accepted and have no effect;
    equal vectors under different keys are separate graph nodes and each costs index memory
    (TODO-926 removes the field);
  - two `commit_pending` calls at the same time, or `clear` during a commit, can leave a stale
    vector or re-insert a drained key into a cleared graph; production has one committer;
  - that `settle_drained` holds the `pending` mutex is enforced by review and the stress check,
    not by a unit test;
  - a search that runs while `commit_pending` applies a batch reads the graph and the pending marks
    at two moments, so that one search can miss a key whose `Upsert` is being committed or list a
    key whose `Remove` is being committed; the index state itself has no such window, and the next
    search sees it. In production the only commit is the startup rebuild, before `set_ready()`,
    so no client search runs alongside it; a listed removed key is still kept out of results by
    the point read;
  - writes after start stay in `pending_snapshot`, which every search scans linearly, until the
    next restart: the only production caller of `commit_pending` is the startup rebuild, and
    `optimize` does not commit the pending queue, so search cost grows with the writes since start
    (TODO-924);
  - `VECTOR_SEARCH` can return fewer than `k` results although `k` matching visible records exist:
    when more than `3k` of the `4k` nearest candidates are invisible (expired but not yet swept, or
    a stale entry) or fail the `filter`; HNSW recall is approximate as well;
  - `create_vector_index` does not backfill records written before it until the next restart
    (TODO-923);
  - `hnsw_m` / `hnsw_ef_construction` are accepted and ignored;
  - a load that races a delete can leave one stale entry; the point read still keeps it out of
    results;
  - index memory is outside `TOPGUN_MAX_RAM_MB`, and start-up time grows with the stored rows of
    vector maps;
  - vector indexes are node-local in cluster mode;
  - there is no public TS helper for encoding a vector record field; an SDK user builds the
    `{ type, data }` map by hand (TODO-925).
- **Maintaining code:** `service/domain/index/vector_index.rs` (`VectorIndex`, `rebuild_from_store`);
  `service/domain/index/mod.rs` (the `Index` contract); `service/domain/index/mutation_observer.rs`
  (`IndexMutationObserver`); `service/domain/query.rs` (`handle_vector_search`);
  `bin/topgun_server.rs` and `network/module.rs` (the rebuild before `set_ready()`).
- **Enforcing test:** `vector_remove_key_removes_without_old_value`,
  `vector_insert_if_absent_keeps_the_existing_entry`,
  `vector_insert_without_a_decodable_vector_drops_the_entry`,
  `vector_insert_without_a_decodable_vector_is_a_no_op_without_an_entry`,
  `vector_same_vector_under_two_keys_gets_two_entries`,
  `vector_remove_key_then_same_vector_under_a_new_key_is_committed`,
  `vector_commit_keeps_the_marks_of_mutations_queued_after_the_drain`,
  `vector_concurrent_insert_if_absent_and_insert_leave_the_insert` (stress check),
  `rebuild_indexes_stored_non_resident_records`, `rebuild_indexes_keys_that_share_a_vector`,
  `rebuild_skips_expired_rows`, `rebuild_backfills_indexes_registered_before_the_call`,
  `rebuild_failed_scan_leaves_done_false_and_continues`, `rebuild_keeps_a_newer_entry`,
  `decodes_a_vector_field_encoded_by_the_ts_client` (`vector_index.rs`);
  `vector_search_returns_a_non_resident_candidate_with_its_value`,
  `vector_search_hides_expired_non_resident`, `vector_search_filter_applies_to_non_resident_candidates`,
  `vector_search_reads_only_candidate_keys`, `vector_search_skips_invisible_candidates_before_the_k_cut`,
  `vector_search_without_factory_answers_with_an_error` (`query.rs`).
- **Integration tests:** `tests/integration-rust/vector-search-restart.test.ts` —
  `AC10: vector search returns a written record`,
  `AC11: after a restart vector search still returns it`,
  `AC12: evict + delete of a non-resident key is not returned`,
  `AC13: an expired record is not returned`.
- **Violation consequence:** vector search returns deleted or expired records, misses records
  after a restart or when another record holds the same vector, or keeps a key under a vector it
  no longer has.
- **Discovered by:** SPEC-405 (the vector-search defects of the server binary); TODO-895.
- **Status:** decided, **enforced**.

### TG-TTL-001: A record's expiry is fixed by its stored value, and no client-facing read returns it once the server clock is past it

- **Scope:** the TTL of `RecordValue::Lww` (`ttl_ms`, `ttlMs` on the wire and in the stored
  msgpack) and of `OrMapEntry`, from every ingest point to every client-facing read.
- **Statement:** a record's expiry is `timestamp.millis + ttlMs` of the stored value, where the
  timestamp is the server's own stamp of the write (LWW `PUT`, `OR_ADD`, a newly accepted tag of
  `ORMAP_PUSH_DIFF`), never a client's write time; it survives WAL, store, eviction and restart,
  and no client-facing read returns the record once the server clock is past it. The TTL rides in
  the stored value itself (row, WAL `Store` frame, OR delta `Add` frame), so nothing outside the
  value can drop it; a known OR tag keeps its stored stamp and TTL when it is pushed again; the
  embedding write-back keeps the expiry instant when it re-stamps a record; a `ttlMs` of 0 is
  stored as no TTL. The whole-map reads (`scan_merged_batches`, `ScanProcessor`), full-text,
  hybrid and vector search (by candidate point read) leave expired records out (`storage/expiry.rs`); Merkle leaf,
  bucket and diff responses are **not** filtered, because they must match the leaf the client
  compares, and carry `ttlMs` so the client hides the record itself; the TTL is not part of the
  Merkle hash.
- **Stated limits:**
  - each reader compares the expiry with its own clock, so readers whose clocks differ disagree
    for the size of the skew;
  - a search page may hold fewer than `limit` hits until the sweep deletes the expired ones;
  - the DataFusion SQL path (`service/domain/table_provider.rs:244`, disabled, `FEATURE_DISABLED`)
    is not covered;
  - a live query window keeps an expired row until the sweep's LEAVE (TG-TTL-002);
  - a live search delivers a write of an OR-Map key, without a value, also when its entries have all
    expired; the sweep's LEAVE removes it. An LWW record that has expired is not delivered, but one
    already in the rows stays until the sweep (`TG-LIVE-002`);
  - the Event Journal is history, not a read of the map: it keeps, and `JournalRead` /
    `getEventJournal` return, the PUT event of a record after it expired, followed by the expiry
    DELETE once swept;
  - the admin and MCP map listings count resident records and may include an expired record not
    yet swept;
  - records stored before the TTL was kept carry none and never expire;
  - an OR entry is anchored at the receipt of the node that first stores its tag. Where nodes
    exchange map data, the sync copies the stored stamp verbatim (`sim_propagate_carries_ttl`) and
    the OR leaf hashes tags only (TG-MRK-001), so the same tag pushed to two nodes before they
    sync keeps two anchors, apart by the gap between the two receipts. Each node's sweep reads its
    own rows against its own clock (`service/expiry.rs` scan, `crdt.rs` `handle_expire_record`),
    so the replica with the earlier anchor expires the entry first, and its tombstone, delivered
    by the sync as an `OR_REMOVE`, removes the live entry of that tag on the other replica whatever
    its stamp (`apply_or_delta`, remove-wins by tag). Until it arrives a reader of the other
    replica can still see the entry, for at most the gap between the two receipts.
- **Maintaining code:** `storage/record.rs` (`RecordValue::Lww`, `OrMapEntry`);
  `storage/expiry.rs` (`lww_is_live`, `entry_is_live`, `is_visible`, `retain_live`);
  `service/domain/crdt.rs` (`lww_record_to_record_value`, the `OR_ADD` entry, `stored_ttl_ms`);
  `service/domain/sync.rs` (push-diff ingest, the leaf / bucket / diff responses);
  `storage/factory.rs` `scan_merged_batches`; `dag/processors.rs` `ScanProcessor`;
  `service/domain/search/` and `service/domain/query.rs` (search outputs);
  `service/domain/embedding/hook.rs` (write-back).
- **Enforcing test:** `lww_put_stores_ttl`, `or_add_stores_ttl`, `lww_put_with_ttl_zero_stores_none`
  (`crdt.rs`); `push_diff_stores_ttl`, `push_diff_stamps_new_entry_at_receipt`,
  `lww_leaf_response_carries_ttl`, `lww_diff_response_carries_ttl`, `lww_bucket_response_carries_ttl`,
  `or_leaf_response_carries_ttl`, `merkle_leaf_hash_ignores_ttl` (`sync.rs`);
  `ttl_survives_wal_replay_of_a_store_frame`, `ttl_survives_wal_replay_of_an_or_delta_add_frame`,
  `ttl_survives_eviction_and_reload_from_the_durable_store`, `lww_is_live_boundaries`,
  `entry_is_live_boundaries` (`storage/expiry.rs`); `scan_merged_hides_expired_non_resident`
  (`storage/factory.rs`); `scan_processor_bounded_hides_expired_resident`,
  `scan_processor_bounded_hides_expired_stored`, `scan_processor_unbounded_hides_expired_stored`
  (`dag/processors.rs`); `fts_search_hides_expired_hit`,
  `live_search_never_sends_a_record_that_has_expired` (`search/mod.rs`),
  `hybrid_search_hides_expired_with_include_value` (`search/hybrid.rs`),
  `vector_search_hides_expired_resident`, `vector_search_hides_expired_non_resident`,
  `vector_search_skips_invisible_candidates_before_the_k_cut` (`query.rs`);
  `rebuild_skips_expired_rows` (`vector_index.rs`); `embedding_write_back_keeps_expires_at`
  (`embedding/hook.rs`); `sim_propagate_carries_ttl` (`sim/cluster.rs`);
  `concurrent_or_remove_preserves_convergence` (`tests/simulation/proptest_sim.rs`).
- **Integration tests:** `tests/integration-rust/record-ttl.test.ts` — the filter case (sweep
  off), the pull case (`ttlMs` reaches a client that syncs later), the restart case and the
  eviction case; `tests/integration-rust/vector-search-restart.test.ts` —
  `AC13: an expired record is not returned` (vector and hybrid `semantic`, before and after a
  restart); `tests/integration-rust/engine-upgrade.test.ts` (opt-in, two binaries) — a TTL record
  written by the older binary keeps its TTL across the forward migration to RocksDB, then is hidden
  and swept once it expires.
- **Violation consequence:** an "expiring" record is kept and served for good, or reappears after a
  restart or an eviction, or lives longer than its TTL because it was re-anchored.
- **Discovered by:** TODO-906 (SPEC-403 family); TODO-721.
- **Status:** decided, **enforced**.

### TG-TTL-002: The sweep removes a record only while it is still expired, and only as an ordinary delete

- **Scope:** the expiry sweep (`service/expiry.rs`) and `Operation::ExpireRecord`
  (`service/domain/crdt.rs` `handle_expire_record`), and the client's expiry prune
  (`LWWMap.pruneExpired`, `SyncEngine`).
- **Statement:** the sweep removes a record only if, under the key's writer, it is still expired
  (and, for LWW, still the record the sweep saw), and only through the ordinary REMOVE / OR_REMOVE
  apply and fan-out: the same `apply_single_op`, fan-out lane (`TG-FAN-001`) and journal path as
  a client remove, the journal event carrying
  `metadata.reason = "expired"`. `ExpireRecord` is built by the server, dispatched through the
  partition dispatcher with `System` origin and never classified from a client message
  (TG-AUTHZ-001). A client drops expired LWW records itself, without a tombstone or a message, on
  a one-second timer while at least one LWW map is open (also offline) and before it reads a map's
  LWW root; a key with an unsynced PUT is kept until the PUT is acknowledged. A client writes no
  expiry tombstone for an OR tag.
- **Stated limits:**
  - deletion latency: a record is deleted at most one sweep interval
    (`TOPGUN_EXPIRY_SWEEP_INTERVAL_MS`) plus one sweep cycle after it expired; a cycle reads the
    stored rows at `TOPGUN_EXPIRY_SWEEP_ROWS_PER_SEC`, so its length grows with the store, and an
    `Overloaded` back-off (at most 5 s) adds to it; it is unbounded while the fan-out lane refuses
    the removal (`TG-FAN-001`): the sweep keeps the candidate and backs off for as long as the lane
    is at a bound, and the record stays hidden from every read (`TG-TTL-001`);
  - the sweep visits no map that resolves ephemeral (`TG-EPH-001`), so the bound above does not hold
    for one;
  - on a store with no durable backend (`STORAGE_BACKEND=null`) a cycle visits each map once and
    takes at most 256 candidates from it; the rest wait for later cycles;
  - the sweep task's exit when the sender of its stop signal is lost, and a counter for failed
    `list_maps` calls, are open (TODO-915);
  - client root convergence: **OR** — every client converges through the server's expiry
    tombstone, delivered by `SERVER_EVENT` OR_REMOVE or by the OR leaf/diff walk, with no
    client-side expiry write and no tombstone pushed; a pre-sweep leaf walk of a 2.x client may re-push the tag as
    a live record, which leaves the server's stored entry, timestamp and TTL unchanged, and after
    the sweep it is ignored. A tag re-pushed after the server's epoch GC pruned its expiry
    tombstone would be stored with a fresh receipt stamp (its TTL restarts); the pruned-tombstone
    resync (TG-MRK-002) is what prevents that. **LWW** — a client that prunes converges once both
    sides dropped the record; while only one side has, the roots differ and the Merkle sync walks
    (never a false "in sync"): if the server still serves the record (not yet swept, or its
    receipt stamp is later than the client's local stamp of an offline write), the walk delivers
    it, the client merges it, shows it until the server-anchored expiry and prunes it again —
    extra walks only, never a push. A client whose clock is behind the server by Δ keeps the LWW
    leaf Δ longer;
  - a client hides its own unsynced or offline entries by its local write timestamp, earlier than
    the server's by up to its offline time — only that client's view, ended when it adopts the
    server's record (LWW) or receives the server's tombstone (OR);
  - a client **without** the prune (an older SDK) keeps the leaf of every expired LWW key it held
    for good, because it ignores the sweep's REMOVE event and LWW sync is pull-only (TODO-736), so
    on a TTL-heavy map such a client's walk never converges. A current client drops the leaf on
    the REMOVE event while it is online and subscribed to the map (`TG-LWW-001`), and through its
    own expiry prune while it is not;
  - convergence is about roots: while the server's tombstone protection is active, a client that
    reports no confirmed epoch on its OR-Map sync init is answered with a full-snapshot resync
    whatever its root (TG-MRK-002).
- **Maintaining code:** `service/expiry.rs` (`SweepState`, `sweep_tick`, `expire_record_op`);
  `service/domain/crdt.rs` `handle_expire_record`; `service/middleware/authorization.rs` (the
  bypass group); `packages/core/src/LWWMap.ts` `pruneExpired`;
  `packages/client/src/SyncEngine.ts` (the prune timer, `pruneExpiredMaps`);
  `packages/client/src/sync/MerkleSyncHandler.ts` (the prune before the root is read).
- **Enforcing test:** `expire_removes_expired_lww_record`, `expire_skips_live_record`,
  `expire_skips_huge_ttl`, `expire_skips_shape_mismatch_as_changed`,
  `expire_parked_before_acquire_skips_after_put`,
  `expire_parked_before_acquire_keeps_or_add_applied_meanwhile`,
  `expire_removes_only_expired_or_tags`, `expire_broadcasts_remove_and_query_leave`,
  `expire_journals_delete_with_reason_expired`, `expire_removes_merkle_leaf_index_entry_and_row`,
  `expire_tombstones_or_tag_in_merkle_leaf_and_row`, `expire_after_tenant_drop_does_not_recreate_map`
  (`crdt.rs`); `classify_never_yields_expire_record`,
  `expire_record_reaches_the_handler_through_the_dispatcher_and_authorization`,
  `sweep_stale_scanned_row_is_skipped_changed`, `sweep_overloaded_keeps_candidate_and_backs_off`,
  `sweep_first_cycle_waits_one_interval_and_cycles_are_spaced_from_start`,
  `sweep_null_store_visits_residents_once_per_cycle_and_caps_candidates`,
  `sweep_queues_or_slots_with_an_expired_entry` (`service/expiry.rs`); on the client,
  `packages/client/src/__tests__/ExpiryPrune.test.ts` (including the interim states (a) and (b))
  and `packages/core/src/__tests__/LWWMap.pruneExpired.test.ts`.
- **Integration tests:** `tests/integration-rust/record-ttl.test.ts` — the sweep case (LEAVE,
  journal DELETE with reason `expired`, a client connected before, a client connecting after) and
  the convergence case, run with the client connected during the sweep and with it reconnecting
  after it.
- **Violation consequence:** the sweep deletes a record written again after it expired, or deletes
  one silently (no LEAVE, no journal event, a stale index or Merkle leaf); or a client's Merkle
  root never matches the server's again after an expiry.
- **Discovered by:** TODO-906 (SPEC-403 family).
- **Status:** decided, **enforced**.

### TG-VAL-001: The value that `set` and `add` return is the value every reader gets, or the write throws

- **Scope:** the TypeScript client: `LWWMap.set`, `ORMap.add`, `TopicHandle.publish`, the filter of
  `query`, `queryOnce` and `queryOncePaged`, `ORMap.remove` by value, and every
  method of `IndexedLWWMap` and `IndexedORMap` that takes a query; these two are in the repository
  and not published.
- **Statement:** a value an app writes is replaced, before its record is made, by what JSON would store
  of it, as a copy that shares no object, array or buffer with it (a `Date` becomes its ISO text, an
  instance a plain object; bytes, `NaN` and the infinities stay, unlike in JSON). Where that would lose
  data the call throws a `TypeError` naming the field and the type, before the clock ticks and before
  any record, op or notification: a built-in without a plain form (told by its tag, so also one of
  another realm), a `bigint` beyond the safe integers, an invalid date, a field named `__proto__`, more
  than 200 levels, which ends a cycle too. The record, memory, listeners, live queries, the local
  storage, the op and the wire hold that copy. A query's filter is converted by the same function,
  where `undefined` stays as given, so a stored date is never compared with a `Date`. `undefined` as
  the value of a filter selects nothing (`TG-PRED-001`); in `where` it is sent as null, because the
  encoding leaves it out and the server would then answer with every row.
- **Why before the record:** Merkle leaves hash keys, stamps and tags, never values, so two devices
  that hold different values have equal roots and no sync ever repairs them. An op that cannot be
  encoded would keep every later one from being sent.
- **Under it:** the serializer honours `toJSON` for values that come another way, and refuses nothing.
  `IDBAdapter` gives what an earlier version stored in the same form, and a record it cannot convert as
  it is; it writes nothing back.
- **Not claimed:** `#private` fields of an instance are dropped without a word, for the writer too;
  TypeScript does not warn an app whose type says `Date`; the predicate of
  `hybridSearch` has only the serializer under it; a query given to the parts of an
  indexed map (`getQueryOptimizer()`, `getLiveQueryManager()`, `getStandingQueryRegistry()`, an index)
  is used as it is; an object got from `get` and changed
  in place without a `set`; a `{}` that an earlier client made of a `Date`; a client of 2.x, which goes on
  writing `{}`; `undefined` as the whole value; `-0` arrives as `0`.
- **Maintaining code:** `packages/core/src/storable.ts` — `toStorable`; its callers in `LWWMap.ts`,
  `ORMap.ts`, `IndexedLWWMap.ts`, `IndexedORMap.ts`, `packages/client/src/QueryHandle.ts`,
  `TopicHandle.ts` and
  `packages/adapters/src/IDBAdapter.ts` (`readable`).
- **Enforcing test:** `packages/core/src/__tests__/storable.test.ts`,
  `packages/client/src/__tests__/storableValues.test.ts`,
  `packages/adapters/src/__tests__/storableOnDisk.test.ts`; over a real server
  `tests/integration-rust/storable-values.test.ts`.
- **Violation consequence:** the writer sees a value that the server and every other device never had,
  with equal roots; the loss is found later, on another device, where it cannot be repaired.
- **Discovered by:** TODO-1082.
- **Status:** decided, **enforced**.

### TG-LWW-001: An online client of a single server that receives an LWW REMOVE server event holds no record and no Merkle leaf for that key, unless it has a pending local PUT of it

- **Scope:** `SyncEngine.applyServerEvent` for `SERVER_EVENT` / `SERVER_BATCH_EVENT` with
  `eventType: 'REMOVE'` and no `record` on a registered `LWWMap`, connected to a single
  (non-cluster) server; the server's REMOVE fan-out (`apply_single_op`, `handle_expire_record`,
  `broadcast_server_event`).
- **Statement:** the server broadcasts an LWW REMOVE (a client's or the expiry sweep's) with no
  record to every connection that queries or follows the map (`TG-SYNC-006`) except the writer. The client, unless the key
  has a pending local PUT (an op-log PUT neither acknowledged nor refused, or a `recordOperation`
  that has not reached the op log), removes the key's record and Merkle leaf without writing a
  tombstone, notifies listeners once if it held a record, and removes the key from storage — also
  when memory held none — before it reports the event's coverage. While the map's restore from
  storage (`TopGunClient.getMap`) runs, the key is remembered for that restore only, and the
  restore does not merge it back; nor does the restore merge a key whose memory already holds a
  record with the `record.timestamp` of one of its pending local writes, PUT or REMOVE (any other
  key, e.g. one whose pending write comes from an earlier session, is merged by stamp). The restore
  puts a record into memory in the step in which its read ends, so whatever reaches the key next is
  decided against it; only the listeners hear of many keys at once. A pending local PUT keeps
  the key: the server orders LWW writes by arrival (`TG-KEY-001`) and that PUT has not arrived.
- **Not claimed:**
  1. The writer itself: it keeps the tombstone of its own remove (TODO-736 (1)).
  2. A key the device has stored that was removed while the client was not connected, or before the
     server took up its request for the map on this connection (`TG-SYNC-006` (b)): the Merkle walk
     does not remove keys the server lacks (TODO-736). A client that was connected all the time and
     opens the map after the remove is such a case.
  3. A connection that neither follows nor queries the map receives no event.
  4. Older SDKs ignore the event and keep the key.
  5. The acknowledgement race: when B's PUT of the key reached the server *before* the REMOVE but
     B receives the REMOVE before B's `OP_ACK`, B keeps its value while the server holds none;
     nothing heals it until the walk can remove keys (TODO-918). The window is not narrow:
     `OP_BATCH` is acked once, after every op in the batch is applied, and the client flushes all
     its pending ops in one batch, so it lasts as long as the server takes to apply B's batch.
     The other order: A's REMOVE waits in its lane, B's later PUT of the key is applied and
     acknowledged, and then the REMOVE reaches B. The PUT is no longer pending and the event carries
     no stamp, so B forgets its newer value; B's own PUT is not sent to B. The server holds the
     value, B does not until its next connection's walk. It concerns every map B follows or queries
     (TODO-918).
  6. A pending PUT kept by this rule, or whose record the restore kept in memory instead of
     merging the stored record, and later permanently `OP_REJECTED` while no server record of the
     key was held during it: the rejection path keeps local values, so B holds a value the server
     never had, in memory and in storage, and the older stored server record is gone locally until
     a walk (TODO-919). A server record held while the PUT was pending is adopted at the refusal
     (`TG-LWW-002`).
  7. Any timestamp comparison outside `TG-LWW-002` (`TG-KEY-001`). This includes a PUT of an
     earlier session still pending while a server PUT of another client with a larger stamp reaches
     memory during the restore: the restore merges by stamp and B shows the other value until that
     PUT is acknowledged; the server ends with B's PUT (arrival order), and at the acknowledgement B
     adopts it under the server's stamp (`TG-LWW-002`) — a stampless acknowledgement leaves the key
     unconfirmed, and the next server record of the key is adopted.
  8. HTTP `/sync` carries no changes of maps (`HttpSyncResponse` holds acks, query answers and
     errors, `core-rust/src/messages/http_sync.rs`), so no REMOVE delta reaches a client over it.
  9. A REMOVE dropped by slow-consumer back-pressure (`try_send_broadcast` drops on a full
     channel, `network/connection.rs`) leaves the key, as for an offline client.
  10. A pending local REMOVE whose `recordOperation` has not committed when the event is applied:
      its `commitWrite` writes the tombstone into storage afterwards, and a reload restores the
      leaf (the writer-tombstone class, TODO-736 (1)).
  11. A key dropped by the client's expiry prune while the map's restore runs and merged back by
      that restore: only the server-REMOVE path is guarded (TODO-920).
  12. A REMOVE applied before the boot op-log load forgets a key whose PUT from an earlier session
      is still queued on disk: the PUT is still sent and wins on the server, and the walk brings
      the key back (TODO-921). Waiting for the load inside `applyServerEvent` is deliberately not
      done, because it would break applying events to memory in arrival order.
  13. A live query on a map never opened with `getMap` registers no map, so the event is a no-op
      and a later `getMap` restores the key from an earlier session's storage.
  14. Cluster mode: a REMOVE and a later PUT applied on different nodes can reach the client on
      different connections out of server order, so the client may forget a key the server holds
      (the Merkle walk heals this direction).
  15. A failed storage removal: the key and its leaf come back at every later restore and no
      further REMOVE arrives (TODO-922).
  16. Several tabs sharing one IndexedDB: another tab's in-flight `commitWrite` can write the key
      back after this tab removed it, and a tab that missed the broadcast keeps it (TODO-922).
  17. A local PUT acknowledged before the running restore reaches its key is no longer pending,
      and the restore's stamp merge decides as before.
- **Maintaining code:** `packages/core/src/LWWMap.ts` `forget`; `packages/core/src/IndexedLWWMap.ts`
  `forget`; `packages/client/src/SyncEngine.ts` (`applyServerEvent`, `pendingPutKeys`,
  `recordOperation`'s in-flight PUT registry, `beginLwwMapRestore` / `endLwwMapRestore` /
  `lwwRestoreSkips`); `packages/client/src/TopGunClient.ts` (`getMap`'s restore);
  `packages/server-rust/src/service/domain/crdt.rs` (`apply_single_op` REMOVE arm,
  `handle_expire_record`, `broadcast_server_event`).
- **Enforcing test:**
  `expire_broadcasts_remove_and_query_leave` (`crdt.rs`; pins `record: None` on the REMOVE event);
  on the client, `packages/client/src/__tests__/LwwRemoveEvent.test.ts` ("a REMOVE event drops a
  live key from memory, the Merkle tree and storage, and notifies once", "a REMOVE event keeps a
  key with an unsynced PUT in the op log", "a REMOVE event keeps a key whose PUT has not yet
  reached the op log", "a PUT whose commit failed does not keep the key", "a rejected PUT does not
  keep the key", "a REMOVE event drops the tombstone of a pending local REMOVE and leaves the op
  queued", "a REMOVE event for an absent key changes nothing in memory and still removes the key
  from storage", "a REMOVE event never records an op", "a REMOVE inside SERVER_BATCH_EVENT is
  applied like a single event", "a storage removal that fails is logged and does not stop coverage
  reporting", "a REMOVE that arrives during the map restore is not undone by the restore", "a
  REMOVE during the restore whose get reads after the removal leaves no key", "the restore-scoped
  set is dropped when the restore ends", "the restore does not overwrite a local set whose PUT is
  pending", "the restore does not undo a local remove that is pending", "the restore merges a key
  whose only pending PUT came from an earlier session", "the
  restore merges by stamp when memory holds a record other than the pending PUT");
  `packages/client/src/__tests__/mapNotifications.test.ts`, under "and a key changes after it was read
  and before its step ends" ("a REMOVE of the server is not undone", "a server record with an earlier
  stamp does not replace it, in memory or on the disk", "a write that is acknowledged already is not
  replaced by a stored record with a later stamp"); and
  `packages/core/src/__tests__/LWWMap.forget.test.ts` (`LWWMap.forget`, `IndexedLWWMap.forget`).
- **Integration tests:** `tests/integration-rust/lww-remove-event.test.ts` — "client delete
  reaches an online client", "expiry-sweep variant", "Merkle parity after the delete".
- **Violation consequence:** a deleted LWW key stays visible on online clients (`map.get`,
  `useMap`) and its leaf keeps their LWW root from ever matching the server's; or a client's own
  unsynced PUT disappears from its view while the server keeps it.
- **Discovered by:** TODO-908 (TODO-906 research).
- **Status:** decided, **enforced**.

### TG-LWW-002: A single-server client holds, for every LWW key with no pending op, the record of the server's winner or a record the server applied after it, whatever the client's clock

- **Scope:** the TS client (`SyncEngine`, `LWWMap` / `IndexedLWWMap`) connected over WebSocket to a
  single (non-cluster) server whose `OP_ACK` carries `stamps` (`TG-KEY-001`: for one key the
  server mints its stamps under the key's writer, so stamp order is the server's apply order);
  every route by which a server LWW record reaches the client — `SERVER_EVENT` /
  `SERVER_BATCH_EVENT` PUTs, Merkle walk leaves (`SYNC_RESP_LEAF`) and the stamp entries of the
  client's own acknowledgements. Client clocks ahead of, behind or equal to the server's.
- **Statement:** *pending* = an LWW op of the key (PUT or REMOVE) in the op log, neither
  acknowledged nor refused, or a `recordOperation` of the key that has not reached the op log.
  1. *Stamp.* The server acknowledges each accepted LWW PUT with a record and each REMOVE with the
     stamp it minted for that apply (for a PUT the one it stored and broadcast); a replayed operation
     (`TG-SYNC-005`) gets no `stamps` entry. One sent over WebSocket with an id, of the class this
     rule stamps, gets a `replayStamps` entry `r` (`TG-LIVE-008` (c)), which is not a record stamp
     and is not settled.
  2. *One path, pending keys hold.* Every stamped server record of a key goes through one decision
     path. While the key is pending, memory and storage are not touched: the record is held, the
     highest stamp kept, over server records and over the key's own acknowledged-op records
     separately. A server REMOVE event for a pending key clears what is held and marks the key
     *remove-seen*: until it settles, an own acknowledged-op record counts only for the key's latest
     local op.
  3. *Settle at the acknowledgement.* Every stamp entry of an acknowledgement yields its op's record
     under the server stamp (a tombstone for a REMOVE), whatever record memory holds; the entries are
     read before the batch match, so an acknowledgement that matches no sent batch still delivers
     them. When a key stops being pending, the highest held or yielded record is adopted — in memory
     with its Merkle leaf, without notifying listeners when only the stamp changes — and all records
     adopted by one acknowledgement are written to storage in one `batchPut`. With nothing held or
     yielded (every acknowledged op of the key was stampless) the key is marked *unconfirmed*.
  4. *Not pending.* A stamped server record for an *unconfirmed* key is adopted whatever its stamp;
     for any other key it is merged by stamp, and both sides are then server stamps.
  5. *Refusal.* A permanent `OP_REJECTED` that ends the key's pending state adopts the highest held
     record; with nothing held the local value stays (TODO-919). A retryable refusal settles
     nothing. A `recordOperation` that releases the key without reaching the op log settles it the
     same way. An op dropped by back-pressure (`drop-oldest`) that ends the key's pending state settles
     it like a stampless acknowledgement: the highest held record, else *unconfirmed* — the server may
     or may not have the op.
  6. *Connection.* Held records, kept acknowledged records and *remove-seen* marks are dropped when
     the connection generation changes, on a lost connection or on `resetConnection()`; *unconfirmed*
     marks are kept.
  7. *Late entries.* An acknowledged LWW op with another sent frame still unanswered keeps its
     record in memory until that frame is answered or the connection generation changes; a late
     stamp entry for it is placed like a server record (held if the key is pending again, else 4).

  So a record reported `synced` holds the server's value for the key, and after an online write is
  acknowledged the writer's LWW root for a puts-only map equals the server's (`TG-MRK-002`).
  **Exception:** a key the server has removed (TODO-736). A record the device has stored stays when
  the remove was applied while the client was not connected, and also when it was applied before the
  server took up the client's request for the map on this connection — so on a client that was
  connected all the time, if it opens the map only after the remove.
- **Not claimed:**
  1. Cluster mode: stamps minted by different nodes and forwarded (`Verbatim`) operations; the
     entries carry a node id each, the behaviour is not claimed.
  2. A server without `stamps` (an older release) with this client: acknowledged keys take the
     stampless path (*unconfirmed*), and the race between an acknowledgement and the key's event lane
     can then adopt an older event.
  3. Records acknowledged before the upgrade keep their client stamp until the key's next write or
     next server record; with a clock ahead and a different server value they stay until then. The
     same holds for a key whose acknowledgement `batchPut` failed (memory holds the server stamp,
     storage the client stamp), and for the restore race: `TopGunClient`'s map restore merges a
     stored record by stamp, so a pre-upgrade record (client stamp, clock ahead) read before an
     adopted server record was persisted can overwrite the adopted record in memory.
  4. A reload between a stampless acknowledgement and the key's next server record: *unconfirmed*
     is in memory only, so the record falls back to stamp comparison after the reload.
  5. Server REMOVE events carry no stamp, so the client cannot place one against its own ops. Two
     cases stay wrong until the key's next server record, each as wrong as before this invariant: a
     pending PUT X whose ack arrives after a foreign PUT E and a REMOVE R that the server applied
     after X (the client settles on X, the server removed the key); and an own op applied after the
     REMOVE that is not the key's latest local op (X1 = PUT, X2 = REMOVE, applied X2, R, X1: the
     client ends on X2's tombstone). The full fix is a stamped REMOVE event (TODO-918). A
     `QUERY_UPDATE` of an LWW remove on the writing connection's own live queries carries its
     `OP_ACK.stamps` stamp (`TG-LIVE-008`); the `SERVER_EVENT` REMOVE, and the remove's
     `QUERY_UPDATE`s on every other connection, carry none.
  6. A refused op with no held record: the local value stays (TODO-919).
  7. HTTP `/sync` acknowledgements carry no stamps.
  8. Client-side TTL visibility under skew: the client decides expiry by its own clock, the server
     by the server clock (`TG-TTL-001`). The writer's own TTL record now carries the server stamp, so
     on a device ahead by more than the TTL it is hidden locally from the acknowledgement on, as
     every TTL record from another device already was; and the client's prune before a root
     comparison (`TG-TTL-002`) drops keys the server still holds for up to the skew, which costs
     walks, not correctness.
  9. Embedding write-back stamps (wall clock, synthetic node id; `TG-KEY-001` Not claimed): a
     write-back after the acknowledgement changes the server's stamp without an event the writer
     would order by the acknowledgement's stamp.
  10. The test clock (`setClockOffset`) skews only a participant's HLC — stamps, tags and expiry —
      not its timers, heartbeat or token checks.
  11. Two ops on one key applied by the server in another order than they were made, the later-made
      one replayed across a reconnect. One client's ops of a key do not leave side by side
      (`TG-SYNC-004` (f)), so this needs a copy the server does not recognise, two tabs that sent the
      same rows, or a cluster: X1 acknowledged with a stamp on the old connection, X2 applied there too but acknowledged only as
      a replay on the new one. The held records are dropped at the reconnect (6), so the key settles
      *unconfirmed* on the local X2; if the server holds X1, the client shows X2 until the key's next
      server record, which it adopts whatever its stamp.
  12. A late stamp entry whose op is no longer kept (its unanswered sends reached zero, or the
      connection generation changed) is ignored.
  13. The writer's own REMOVE: its acknowledgement settles the key on a tombstone under the server's
      stamp, while the server keeps no record of a removed key, so the writer's root differs from the
      server's as it did before this invariant (`TG-LWW-001` Not claimed 1, TODO-736 (1)).
- **Maintaining code:** `packages/core/src/LWWMap.ts` `adopt`; `packages/core/src/IndexedLWWMap.ts`
  `adopt`; `packages/client/src/SyncEngine.ts` (`applyServerLwwRecords`, `placeServerLwwRecord`,
  `applyOpAck`, `settleAckedLww`, `settleLwwKey`, `holdOwnLwwRecord`, the held / unconfirmed /
  remove-seen state, the unanswered-send counts and kept acknowledged records, the refusal,
  `recordOperation` and back-pressure drop release paths, the connection-generation reset);
  `packages/client/src/sync/MerkleSyncHandler.ts` (walk leaves through the engine);
  `packages/client/src/sync/BackpressureController.ts` (`onOpDropped` gets the dropped entry);
  `packages/server-rust/src/network/handlers/websocket.rs` (`ack_stamps`);
  `packages/server-rust/src/service/domain/crdt.rs` (`AckStamps`);
  `packages/core-rust/src/messages/sync.rs` (`OpAckPayload.replay_stamps`).
- **Enforcing test:**
  `the_aggregated_ack_names_the_stamp_each_lww_write_was_broadcast_with` and
  `a_replayed_op_is_acked_with_no_stamp` (`network/handlers/websocket.rs`; item 1);
  `op_ack_replay_stamps_round_trip` and `op_ack_without_replay_stamps_matches_the_main_fixtures`
  (`core-rust/src/messages/sync.rs`; item 1's `replayStamps`); on the client,
  `packages/client/src/__tests__/LwwClockAhead.test.ts` (the device an hour ahead and its control,
  and the arms at +1 h and −1 h: "pending write not overwritten by an older event", "event of a
  write applied after the pending op wins at its ack", "older event after the ack does not win",
  "two ops on one key applied by the server in reverse order", "pending REMOVE, server applies X,
  E, R, both events before X's results-less ack → client ends removed", "X1 PUT acked, X2 REMOVE
  pending, foreign R applied, X2 permanently refused → client ends removed", "server applies X2,
  X1, R, acks X1 then X2, R's event before / after X1's ack → ends on X2's tombstone", "held winner
  during a `recordOperation` whose commit fails is adopted", "refused PUT ends on the held winner",
  "old-connection held record not adopted at a replayed ack", under "`resetConnection()` with a write
  pending" (shown red with the held records kept over the reset, M5): "the write goes out at the
  first admission and is not replaced by an older held record", "a handshake waiting for its token
  across the reset sends nothing on the new socket" and "a sync start waiting for storage across the
  reset sends nothing on the new socket", "replayed copy's stampless ack before
  the original's stamped ack", "NO_AUTH double apply with an interleaved foreign write", "walk leaf
  of a write applied after the pending op is held, then wins at its ack", "walk leaf below the
  device clock is adopted for a key acked with no stamp", "an earlier session's op is the key's
  latest local op after a REMOVE event", "two earlier-session ops of one key, read in row-id order /
  in reverse row-id order: the later one's record wins after a REMOVE event", "two earlier-session
  ops of one key whose ids cannot be ordered: neither is placed after a REMOVE event", "a write
  committed while the op log is read stays the key's latest local op", "a write committed while the
  op log is read, and read with it, stays its latest local op", "an earlier session's op of a map
  not opened is stored under the server's stamp at its ack", and under "a pending op dropped by
  back-pressure settles its key": "on the server record held while it was pending", "unconfirmed
  with nothing held: the next server record is adopted", "not while a newer op of the key is still
  pending: it ends on that op at its ack"); `packages/client/src/__tests__/QueryManager.confirmCompat.test.ts`
  (an `OP_ACK` with `replayStamps` settles the map as one without it); and the
  `adopt` tests of `packages/core/src/__tests__/LWWMap.test.ts` and `IndexedLWWMap.test.ts`.
- **Integration tests:** `tests/integration-rust/clock-skew.test.ts` — three clients at +1 h,
  −1 h and 0: S1 LWW put conflict in every write order (red with the previous client on its arm
  "the +1 h write acked first, a 0-skew write later", and with a 0-skew writer unaware of the +1 h
  write), S2 remove, S3 OR-Map, S4 TTL, S5 live queries (every key on every client,
  the writer's own writes included), S6 reconnect with root parity and no `MERKLE_REQ_BUCKET` on the next sync, S7 HLC
  floors; every scenario checks memory = storage = a fresh on-time client's read, and `synced`
  only with that value.
- **Violation consequence:** a device whose clock is ahead keeps a losing write and reports it
  `synced`; its storage brings the loser back after a reload; its LWW root never matches the
  server's, so every sync walks.
- **Discovered by:** TODO-1111 / TODO-1112 (SPEC-450a, SPEC-450b).
- **Status:** decided, **enforced**.

### TG-WS-001: An outbound message a client connection's writer dequeues reaches the client whole and, except as `TG-WS-004` allows on a chunk-capable connection, in queue order, whatever its size; no frame exceeds the connection's write buffer

- **Scope:** `outbound_task` for client WebSocket connections (`network/handlers/websocket.rs`).
- **Statement:**
  - (a) on a connection without the chunk capability, and on a chunk-capable connection for a
    message of at most `outbound_chunk_len` bytes (`TG-WS-002`), every dequeued
    `OutboundMessage::Binary` is sent as one WebSocket message whose frames each carry at most `ConnectionConfig::outbound_fragment_len()` bytes
    (`ws_max_write_buffer_size − ws_write_buffer_size − 10`, 393 206 at the defaults). A message
    of at most that length is one `Binary` frame with `fin` set, the frame it was before; a longer
    one is a `Binary` frame without `fin`, `Continue` frames, and a last `Continue` frame with
    `fin` (RFC 6455 §5.4). Since a frame and its header always fit the write buffer, the transport
    never refuses one.
  - (b) the frames of one message are written consecutively, so on a connection without the chunk
    capability wire order equals queue order (the order TG-LIVE-001(a) states at enqueue). On a
    chunk-capable connection it holds for every pair `TG-WS-004` does not except: a message of at
    most `C` bytes may be written between the `CHUNK`s of an earlier passable message. Control
    frames tungstenite sends by itself (a Pong, a Close reply) may come between two frames of a
    message, which RFC 6455 allows.
  - (c) the writer never ends a connection because of a message's size. It still ends on a send
    error (a closed or broken socket) and on `OutboundMessage::Close`.
- **Not claimed:**
  - the size of what producers materialise: a response is built whole in memory, bounded by
    `max_query_records` × row size (TODO-532);
  - a byte bound on the outbound queue, which is bounded at 256 messages, not in bytes
    (TODO-931 (c));
  - the cluster link: `LengthDelimitedCodec::new()` in `cluster/formation.rs` keeps tokio-util's
    default 8 MiB frame limit, and a forwarded response above it is not covered (TODO-1032);
  - the client heartbeat: see `TG-WS-003`;
  - HTTP `/sync`;
  - client memory.
- **Maintaining code:** `ConnectionConfig::outbound_fragment_len` (`network/config.rs`);
  `ws_config`, `message_frames`, `outbound_frames`, `outbound_task`, `send_outbound_message`
  (`network/handlers/websocket.rs`).
- **Enforcing test:** `frame_builder_shapes_at_every_boundary`, `writer_delivers_every_size_whole_in_order`,
  `whole_message_writer_keeps_the_legacy_frames`,
  `writer_pends_on_slow_reader_without_closing`, `writer_answers_ping_between_fragments`,
  `writer_stops_cleanly_on_close_between_fragments` (inline in `websocket.rs`);
  `connection_config_defaults` (`config.rs`).
- **Integration tests:** `tests/integration-rust/large-response.test.ts` — a `queryOnce` answer
  above 512 KB and one above 2 MB, and a ~4.4 MB live snapshot followed by a 4 000-hit search on
  the same client, each 5 of 5 with no disconnect (through `CHUNK`s, since `TopGunClient` opts in);
  case D, a raw client without the opt-in receiving a >4 MB answer as one WebSocket message.
- **Violation consequence:** a response larger than the write buffer (a query, search or sync
  answer, or a live snapshot) closes the connection instead of reaching the client, and the
  client reconnects into the same failure for as long as it runs.
- **Discovered by:** TODO-1031 (SPEC-423 run).
- **Status:** decided, **enforced**.

### TG-WS-002: On a client connection opened with `tg_chunks=1`, a dequeued message longer than `outbound_chunk_len` reaches the client as `CHUNK` messages whose `data` concatenates to it, its `CHUNK`s in order and, except as `TG-WS-004` allows, consecutive and in queue order

- **Scope:** `chunk_capability`, `OutboundFraming::new`, `outbound_frames`, `chunk_frames`,
  `outbound_task` (`network/handlers/websocket.rs`); `ConnectionConfig::outbound_chunk_len`
  (`network/config.rs`); the `CHUNK` reassembly in `packages/client/src/sync/WebSocketManager.ts`
  (`ChunkReassembler`, `MAX_REASSEMBLY_BYTES`); `withChunkCapability`
  (`packages/client/src/connection/SingleServerProvider.ts`).
- **Statement:**
  - (a) a connection is chunk-capable iff its upgrade request's query holds, as one `&`-separated
    pair, exactly `tg_chunks=1` (no percent-decoding, any other value or case is not). The framing
    is fixed when the writer is built and never changes for the connection.
  - (b) the effective chunk length `C` is `min(max(outbound_chunk_len, 1), outbound_fragment_len() − 32)`
    (65 536 at the defaults); when `outbound_fragment_len() < 33` no connection is chunk-capable.
  - (c) on a chunk-capable connection a dequeued `OutboundMessage::Binary` of `n ≤ C` bytes is sent
    exactly as under `TG-WS-001`; one of `n > C` bytes is sent as `k = ⌈n / C⌉` `CHUNK` messages,
    in order; they are consecutive except that, for a passable message, messages of at most `C`
    bytes may be written between them (`TG-WS-004`). A `CHUNK` is the MsgPack map `{"type": "CHUNK", "last": bool, "data": bin}` with keys in that
    order, `CHUNK` `i` carrying bytes `[i·C, min((i+1)·C, n))`, none empty, `last = true` only on
    the final one. Each `CHUNK` is two frames: a `Binary` header frame without `fin` and a
    `Continue` frame with `fin` whose payload is a zero-copy view of the message buffer; one flush
    per `CHUNK`.
  - (d) every `CHUNK` of a message is written before the next queued message, a queued
    `OutboundMessage::Close` included, except that on a chunk-capable connection messages of at
    most `C` bytes may be written between the `CHUNK`s of a passable message (`TG-WS-004`);
    tungstenite's own control frames may come between frames, as in `TG-WS-001`(b).
  - (e) the TS client (`SingleServerProvider`) opens its socket with `tg_chunks=1` added to the
    configured URL as text (every other byte kept, never twice; `getUrl()` unchanged), and
    `WebSocketManager` reassembles a sequence before routing; no `CHUNK` is routed. A whole message
    that arrives inside a sequence is routed at once and the sequence goes on (`TG-WS-004`). A
    malformed `CHUNK`, a sequence above `MAX_REASSEMBLY_BYTES` (2^30 bytes) and a reassembled
    message that does not decode each discard the sequence and force a reconnect, so the message
    is recovered by resync, never silently dropped. No guard is lost by routing a message inside a
    sequence: WebSocket over TCP delivers frames reliably, in order and once, so a lost or doubled
    `CHUNK` can only be a server bug, and every message the writer chunks reassembles byte for
    byte (S2, S3 of `TG-WS-004`). The buffers are cleared on the provider's `connected` and on its
    `disconnected`, each on its own.
- **Not claimed:**
  - clients that do not send the pair (raw `ws`, custom providers, `ConnectionPool`): they get the
    `TG-WS-001` framing;
  - servers built before this change: they ignore the query, and the client gets whole messages;
  - overtaking: see `TG-WS-004`;
  - client memory during reassembly: up to about twice the message, at most about 2 GiB; a device
    with less memory can still fail on a legal message below the cap;
  - a message above 1 GiB (possible at default settings with 10 000 rows averaging more than
    ~107 KB, or with a raised `max_query_records` or a producer it does not clamp; the server has
    no outbound bound, TODO-532) is never delivered to a chunked client: it reconnects with
    backoff each time the message is resent;
  - a server configured with `outbound_fragment_len() < 33`: every connection uses the
    `TG-WS-001` framing, so a large message is one invisible WebSocket message and the client
    heartbeat behaves for it as without chunking;
  - a deterministic server bug that sends an undecodable reassembled message makes the client
    reconnect with its existing backoff for as long as the bug lasts (visible, not a silent stale
    view);
  - compression of large messages (TODO-1037).
- **Maintaining code:** see Scope.
- **Enforcing test:** `chunk_capability_needs_the_exact_pair`, `chunk_builder_shapes_at_every_boundary`,
  `outbound_framing_clamps_the_chunk_length`, `whole_message_writer_keeps_the_legacy_frames`;
  for (c)–(d) on ordered messages `chunked_writer_sends_every_chunk_before_the_next_message`,
  `chunked_writer_sends_a_queued_close_after_the_last_chunk`,
  `chunked_writer_answers_ping_between_chunks`, `nothing_passes_an_ordered_message` and
  `an_ordered_message_waits_for_the_answer_and_holds_what_follows` (inline in `websocket.rs`);
  `connection_config_defaults` (`config.rs`); on the client,
  `packages/client/src/__tests__/ChunkReassembly.test.ts` (T5, T6, T7', T7'', T10, T11) and the "chunk opt-in
  on the opened URL" cases of `packages/client/src/__tests__/SingleServerProviderReconnect.test.ts`.
- **Integration tests:** `tests/integration-rust/slow-link-heartbeat.test.ts` A and B (a ~4.1 MB
  live snapshot at 1 Mbit/s and a ~512 KiB one at 0.4 Mbit/s reach a `TopGunClient` in another
  process with no disconnect); `tests/integration-rust/large-response.test.ts` D (a client without
  the pair gets a >4 MB answer as one WebSocket message and never a `CHUNK`).
- **Violation consequence:** on a slow link a large message is invisible to the client until it
  completes, the heartbeat reconnects, and the resubscribe resends it (livelock); or a chunked
  message reaches the client changed, reordered or not at all.
- **Discovered by:** TODO-1033 (SPEC-427 review).
- **Status:** decided, **enforced**.

### TG-WS-003: The TS client's heartbeat reconnects only while a `PING` is outstanding and more than `timeoutMs` has passed since the last inbound message; every inbound WebSocket message counts

- **Scope:** `packages/client/src/sync/WebSocketManager.ts`: the provider `message` listener,
  `heartbeatTick`, `sendPing`, `heartbeatExpired`, `startHeartbeat`, `isConnectionHealthy`.
- **Statement:**
  - (a) every inbound WebSocket message (a `CHUNK`, a `PONG`, any message, undecodable bytes)
    sets the last-inbound time and clears the outstanding-`PING` flag, before it is decoded.
  - (b) each heartbeat tick first checks `heartbeatExpired(now, lastInbound, pingOutstanding,
    timeoutMs) = pingOutstanding && now − lastInbound > timeoutMs` and forces a reconnect when it
    holds; otherwise it sets the flag and then sends a `PING` if the socket can send. A tick at
    which the socket cannot send still leaves a `PING` outstanding.
  - (c) `isConnectionHealthy` is online, authenticated and not `heartbeatExpired`, so exactly
    `timeoutMs` reads healthy and, with no `PING` outstanding, any age does.
  - (d) bound: with ticks on time the reconnect comes at the first tick more than `timeoutMs`
    after the last inbound message, at most `last inbound + timeoutMs + intervalMs` (20 s at the
    defaults 15 000 / 5 000), plus timer drift.
- **Not claimed:**
  - links on which a single `CHUNK` (64 KiB + header) or a single message ≤ `C` takes longer than
    `timeoutMs`: by arithmetic below about 35 kbit/s, not measured; the measured floor is
    0.3 Mbit/s;
  - reconnects not caused by the heartbeat: the `TG-LIVE-003` owed-loss disconnect still fires
    when OR-Map `SERVER_EVENT`s or live-search updates exceed the link's rate (a live query's
    updates and an LWW map's `SERVER_EVENT`s wait in its stage, `TG-LIVE-004`, which disconnects
    with `stage_overflow` only at its bounds), and while an ordered large message (a large live
    event, a sync response) is sent, since nothing passes it (`TG-WS-004`); a query or search
    answer no longer holds live events behind it;
  - an asymmetric failure (client→server dead, server→client delivering): the client stays
    connected while messages arrive, and the server's reaper closes the connection within
    `idle_timeout + reaper_interval` (70 s at defaults);
  - detection while timers are throttled: after a suspension whose last `PING` was answered, the
    late tick only pings, and the reconnect comes at the tick after it, one `intervalMs` (~5 s)
    later than a rule that ignores the flag;
  - the server-side reap of a hidden tab whose throttled timer sends `PING` less than once per
    `idle_timeout` (TODO-973): this rule removes only the client-side false reconnect;
  - `getLastRoundTripTime` while a `PONG` waits behind `CHUNK`s: it reads the transfer time, not
    the link's RTT;
  - cluster mode, as far as several nodes go: all have one liveness, so a node that falls silent
    while another answers is not given up (TODO-1035).
- **Maintaining code:** see Scope.
- **Enforcing test:** on the server, the `CHUNK` cadence the rule relies on:
  `chunk_builder_shapes_at_every_boundary` (`websocket.rs`); on the client,
  `packages/client/src/__tests__/heartbeat.test.ts`, "Liveness (TG-WS-003)": T1 (predicate
  boundaries and the same-millisecond tie), T2 (throttled ticks), T3 (a stream of `CHUNK`s with no
  `PONG`), T9 (a socket that can no longer send), and the existing 20 s timeout and 16 s unhealthy
  cases (T4).
- **Integration tests:** `tests/integration-rust/slow-link-heartbeat.test.ts` C (a dead idle link
  is detected within [B0 + 10 s, B0 + 21 s], then a fresh server result arrives) and D (a link that
  dies mid-transfer is detected within [B0 + 14 s, B0 + 21 s], then the snapshot completes).
- **Violation consequence:** a slow but live link reconnects while a long message arrives and the
  resubscribe resends it (livelock), or a dead link is never detected.
- **Discovered by:** TODO-1033.
- **Status:** decided, **enforced**.

### TG-WS-004: On a chunk-capable connection, a message queued after another reaches the client first only when the earlier one is a passable answer (`QUERY_RESP`, `SEARCH_RESP`, `HYBRID_SEARCH_RESP` but not one that the search service queued itself for a live hybrid search) longer than `C` and the later one is at most `C` bytes; the TS client applies a live query's updates and its overflow answer after that query's snapshot, and ignores every frame of a superseded send

- **Scope:** `passable`, `PASSABLE_TYPES`, `outbound_task`, `interleaving_writer`,
  `MAX_WAITING_LARGE`, `CLIENT_NOTSENT_LOWAT`, `tune_client_socket`
  (`network/handlers/websocket.rs`) and its call sites (`bin/topgun_server.rs`, `network/module.rs`
  `serve_plain` and `TuningAcceptor`); `WebSocketManager.receive`; `QueryManager`'s wire ids and hold
  (`packages/client/src/sync/QueryManager.ts`); the existing `SearchHandle` / `HybridSearchHandle`
  pre-response holds.
- **Statement:**
  - (a) *Passable.* A message is passable iff its bytes start with a MsgPack map header, then
    `0xa4 "type"`, then a fixstr equal to `QUERY_RESP`, `SEARCH_RESP` or `HYBRID_SEARCH_RESP`.
    Anything else, a truncated or differently encoded prefix included, is ordered. The writer
    reads at most these bytes, and only of a dequeued message longer than `C`.
  - (b) *Writer.* With no passable message in flight the writer behaves as under `TG-WS-002`. A
    passable message longer than `C` is sent one `CHUNK` at a time; after each `CHUNK` the writer
    takes at most the messages that were ready at that moment (`rx.len()`): a message of at most
    `C` bytes is written whole at once, a passable one waits, an ordered one longer than `C` waits
    and stops dequeuing, and a `Close` is remembered and stops dequeuing. At most
    `MAX_WAITING_LARGE` = 8 messages wait; when 8 wait, dequeuing stops. Waiting messages are sent
    in queue order once the one in flight completes, an ordered one with nothing between its
    `CHUNK`s. A remembered `Close` is written after the message in flight and every waiting one.
    While a message is in flight the writer awaits only the socket, never the queue.
  - (c) *Order.* For messages `a` queued before `b`, `b`'s last frame is written before `a`'s only
    if `a` is passable, longer than `C`, and `b` is at most `C` bytes. Messages of at most `C`
    bytes keep queue order among themselves, passable messages keep queue order among
    themselves, and nothing passes an ordered message or a `Close`. Connections without the
    capability run the `TG-WS-001` writer unchanged.
  - (d) *Client.* `WebSocketManager` routes a whole message that arrives inside a `CHUNK`
    sequence at once and keeps the sequence. Every `QUERY_SUB` a `QueryManager` sends carries a
    new wire id (a UUID; `QueryHandle.id` is never sent); `QUERY_UNSUB` and `QUERY_SYNC_INIT`
    carry the current one, and a second subscribe without an unsubscribe first unsubscribes the
    earlier send. `QUERY_RESP` and `QUERY_UPDATE` are routed only to the handle whose current wire
    id they carry, so every frame of a superseded or unknown send is ignored. From a live
    handle's send until that send's first `QUERY_RESP`, its `QUERY_UPDATE`s are held, and a
    `QUERY_SNAPSHOT_OVERFLOW` answer that arrives first is held too; both are applied, in
    arrival order, right after that `QUERY_RESP`. The overflow resubscribe therefore starts only
    after the old snapshot arrived.
  - (e) *Kernel bytes.* Every accepted client socket gets `TCP_NODELAY`, so a small message is not
    held back for an earlier one's acknowledgement. On Linux it also gets `TCP_NOTSENT_LOWAT` =
    `CLIENT_NOTSENT_LOWAT` (16 384 bytes), so the server's socket holds at most that plus one
    send's segment of unsent bytes ahead of a small message. A failed `setsockopt` logs one `WARN`
    per process and option and the connection is served as before.
  - Arguments (stated, not tested separately): an `OP_ACK` passing a snapshot brings no row, since
    it carries no data and rows come only from `QUERY_RESP` / `QUERY_UPDATE`: it can only end an own
    write of a live query on a stream row already received (or, with no stamp, on the own value), or
    leave it open until that snapshot (`TG-LIVE-008` (d)); a small `SYNC_RESP_*`
    passing a large `QUERY_RESP` is safe, since a `QUERY_RESP` does not touch a map's apply
    coverage; a small `SERVER_EVENT` never passes a large sync response, because sync responses
    are ordered; a large live event keeps its place, so a later write of the same key never
    completes before it (`TG-LIVE-001`(b)).
- **Bounds:**
  - server memory per connection: at most 256 queued + 1 in flight + 8 waiting messages;
  - a small message waits at the writer for at most the rest of one `CHUNK` plus the small
    messages queued before it; on Linux the server's socket holds at most `L` + one segment of
    unsent bytes ahead of it;
  - a passable answer advances one `CHUNK` per gap; a gap writes at most the messages ready at its
    start (at most 256);
  - a `Close` queued during a transfer is written after the rest of the message in flight and the
    waiting ones; where the handler awaits the writer, that wait is still capped at 2 s.
- **Not claimed:**
  - buffering below the server's socket (reverse proxies, the network's bottleneck queue, the
    client's receive buffer), and on platforms other than Linux the server's send buffer too:
    `TCP_NOTSENT_LOWAT` is set only on Linux (on macOS neither socket2 0.6.2 nor libc 0.2.182
    exposes it);
  - end-to-end order on macOS: the writer's order (c) holds there too, but the server's send
    buffer and the receiving side's buffers are auto-tuned up to 4 MiB and can hold most or all of
    an answer, so a passed message can still reach the client after it: in R8 G on a Mac, a write
    8 s into a ~4.1 MB transfer arrived after the whole answer in 2 of 9 runs of the final head
    series (3 of 12 with the first run), and in R8 F a `queryOnce` during the transfer timed out at
    its 5 s default in 9 of 9 (it settled at ~1.63 of 4.17 MB), so on macOS a `queryOnce` during a
    transfer is not shown to settle within 5 s; the end-to-end predicates are asserted on Linux
    only;
  - order and delay over `NetworkModule`'s TLS serving path (`serve_tls`, through `axum_server`),
    which the binary does not use; its sockets are tuned as plain ones;
  - `queryOnce`'s 5 s default at 0.3 Mbit/s through the test proxy, whose derived bound is ~10.1 s;
  - an ordered large message (a large live event, a sync response, a topic or journal push) still
    holds every message behind it, so a large sync response during a reconnect on a slow link can
    still trigger the owed-loss livelock (TODO-1038: passable sync responses need an
    apply-coverage ordering argument first);
  - 9 or more large answers queued at once: dequeuing stops until one completes;
  - clients that do not send `tg_chunks=1`, cluster-mode clients (TODO-1035), and HTTP `/sync`;
  - a client built from main between `677fe8b7` and this change: it treats the first passing
    message as a protocol violation and reconnects;
  - live traffic above the link's rate: OR-Map events and live-search updates still disconnect
    (`TG-LIVE-003`), by design; a live query's updates and an LWW map's events are staged, and
    re-snapshot or disconnect (`stage_overflow`) only at the stage's bounds (`TG-LIVE-004`);
  - an answer's transfer time while small messages take a large share of the link: it grows by
    `1 / (1 − f)` for a sustained share `f`, and to one `CHUNK` per 256 small messages when the
    queue is kept full;
  - a `loadMore` page that arrives during a resubscribe's hold is applied at once (its rows are
    replaced by the new snapshot, as without the hold);
  - compression (TODO-1037).
- **Maintaining code:** see Scope.
- **Enforcing test:** inline in `websocket.rs`: `passable_is_true_only_for_the_three_answer_types`
  (S1); `small_messages_pass_an_answer_between_its_chunks`, `nothing_passes_an_ordered_message`,
  `an_ordered_message_waits_for_the_answer_and_holds_what_follows`,
  `answers_are_sent_one_after_another_in_queue_order`,
  `a_full_waiting_list_stops_dequeuing_until_an_answer_completes`,
  `a_close_is_written_after_the_answer_and_nothing_after_it`,
  `small_messages_streamed_during_an_answer_are_all_written_in_order`,
  `an_answer_completes_against_a_producer_that_awaits_a_slot`,
  `a_gap_takes_only_the_messages_ready_when_it_began`,
  `chunked_writer_answers_ping_between_the_chunks_of_an_answer` (S2);
  `the_writer_keeps_every_order_but_small_after_answer` (S3, a property test);
  `whole_message_writer_keeps_the_legacy_frames_for_an_answer` (S4);
  `a_tuned_client_socket_carries_bytes_both_ways` (S5; reads `TCP_NODELAY`, and
  on Linux `TCP_NOTSENT_LOWAT`); `the_tls_acceptor_tunes_the_socket` (`network/module.rs`). On the client,
  `packages/client/src/__tests__/QueryManager.test.ts` "pre-response hold and wire ids
  (TG-WS-004)" (Q1–Q11) and `ChunkReassembly.test.ts` (T7', T7'').
- **Integration tests:** `tests/integration-rust/slow-link-overtake.test.ts` E (live writes at 7
  and 20 writes/s during a ~4.1 MB snapshot at 1 Mbit/s: no disconnect, rows equal a fresh
  query), F (a `queryOnce` during the transfer settles before it completes), G (a live event of
  another query arrives during it) and H (a client that stops reading for 40 s holds its query
  updates and its LWW map's `SERVER_EVENT`s in its stage, `TG-LIVE-004`, is not disconnected, and
  converges once it reads again); F's and G's end-to-end order, their latency bound and H are
  asserted on Linux only, and recorded elsewhere. The file is opt-in (`pnpm test:integration-rust:slow-link`): on
  Linux it fails unless `net.ipv4.tcp_moderate_rcvbuf` is `0`, so that the proxy's and the child's
  receive buffers stay at `tcp_rmem[1]` instead of growing to megabytes, and F and H fail when the
  proxy's upstream socket holds a receive buffer (`rb` in `ss -tmi`) above 262 144 bytes; CI runs it
  in a job that sets the value and restores it.
- **Violation consequence:** a live query whose update arrives before its snapshot ends on a stale
  row; a superseded send's snapshot reverts a live query's rows; a large live event passed by a
  later write of the same key leaves the older value; or a slow link reconnects through the
  owed-loss disconnect and resends the snapshot (livelock).
- **Discovered by:** TODO-1036 (SPEC-428 Audit v1).
- **Status:** decided, **enforced**.

### TG-WS-005: Once the teardown of a client connection is over, no session registry holds anything of the connection, whatever requests were in flight when it ended

- **Scope:** the end of `handle_socket` (`network/handlers/websocket.rs`) after its read loop, on every
  way out of that loop (a close frame, the end or an error of the socket, a cancelled token, an
  expired or refused token, the server's shutdown). The session registries are those of
  `release_session_state` (locks, topics, counters, live queries and the maps the connection follows
  (`TG-SYNC-006`), journal, live searches and hybrid searches, the frontier's per-connection state) and the owners behind the disconnect observers of
  `ConnectionRegistry::remove` (the sync sessions).
- **Statement:**
  - (a) What the connection holds is released, and the connection leaves the `ConnectionRegistry`,
    once its writer has ended or was aborted, without waiting for a request in flight. The lock of a
    connection that is gone is free however long its requests take.
  - (b) If a request was in flight then, the same release runs once more after the last of them has
    ended. A request is in flight from before its frame's task is spawned until its worker has
    answered, and a worker answers only after the handler has returned or was dropped by the
    operation timeout. So no request can enter the connection into a registry after (b).
  - (c) The client's socket is closed before the wait of (b).
  - (d) A subscribe task outlives its request, but registers only while its reservation is there
    (`TG-LIVE-006`), and both releases drop the reservations of the connection.
- **Relies on:** every release is idempotent and touches only entries of the given connection id, and a
  connection id is never used again; no handler of a request leaves a task behind that enters the
  connection into a registry, but for (d).
- **Not claimed:**
  - A bound on (b). The operation timeout (5 s in the server binary) runs from the start of the
    handler, not from the enqueue, an inbox holds up to 256 operations, an envelope hands its messages
    on one after another, and a handler that blocks its thread is not timed out. Until (b), what a
    late request entered stays: a lock it took is held for nobody that long, also one the connection
    held before and a late request took again. A request that never ends keeps its entry, one waiting
    task and its worker.
  - When the read loop ends: while it waits for a dispatch permit, a cancel or an expired token ends
    it at once, but a client's close only once the frame that waits, and every one sent before the
    close, has been taken up (`TG-LIVE-003`, Not claimed). And the 2 s the teardown waits for a writer
    that is still running (TODO-1019).
- **Maintaining code:** `network/handlers/websocket.rs` — `handle_socket`, `release_session_state`,
  `join_outbound_with_timeout`; `network/connection.rs` — `ConnectionRegistry::remove`;
  `service/dispatch.rs` — `spawn_worker`; `service/middleware/timeout.rs`.
- **Enforcing test:** `nothing_is_left_of_a_closed_connection_with_requests_in_flight`,
  `nothing_is_left_of_a_cancelled_connection_with_requests_in_flight`,
  `nothing_is_left_of_a_dropped_connection_with_requests_in_flight`,
  `nothing_is_left_of_a_drained_connection_with_requests_in_flight`,
  `nothing_is_left_of_a_cancelled_connection_with_an_envelope_in_flight`,
  `a_sync_init_in_flight_when_its_connection_ends_leaves_no_follower` (b);
  `a_lock_is_released_while_every_request_slot_is_in_use` (a), (c);
  `a_connection_cancelled_while_it_waits_for_a_permit_releases_its_lock` (a);
  `the_second_release_leaves_another_owner_alone` (only entries of the given id);
  `a_timed_out_request_ends_the_wait_and_never_runs_on` (the timeout half of (b));
  `an_idle_connection_is_released_once` (`network/handlers/websocket.rs`).
- **Violation consequence:** a lock without a `ttl` stays taken by a connection that is gone until the
  server restarts, and sync sessions and subscriptions of such connections pile up in memory.
- **Discovered by:** TODO-800.
- **Status:** decided, **enforced**.

### TG-EPH-001: A record store of an ephemeral map touches no durable surface

- **Scope:** a record store `RecordStoreFactory` created while its map resolves ephemeral
  (`TG-EPH-002`), and a whole-map merged read of such a map.
- **Statement:**
  - Such a store is built over a null data store, so `put` and `update_in_place` (`Client`,
    `CrdtMerge`), `put_backup`, `get` of an absent key, `remove` and `remove_backup` call no method
    of the durable backend: no WAL frame or sequence, no buffered entry, no write-behind bound, no
    row, registry row, version row or watermark change. Rows the backend already holds under the
    map's name are neither read nor changed.
  - Its observers are exactly what the factories of `with_ephemeral` return for its
    `(map, partition)`; neither the durable observer factories nor the static observers are
    consulted. A durable store's observers are the static ones, then the durable factories'.
  - `scan_merged` / `scan_merged_batches` of an ephemeral map emit its live residents and call no
    backend (`TG-READ-001`).
  - In the production wiring (`build_services`) those factories are the scalar index's and, under the
    `datafusion` feature, the Arrow cache's, in that order: never the search, Merkle or embedding
    factory.
  - The eviction tick visits the stores created durable and no other, on every backend, so ephemeral
    memory neither triggers eviction nor is evicted.
  - The expiry sweep visits no map that resolves ephemeral, on either backend: no scan, no resident
    visit, no row of its budget (`TG-TTL-002`).
  - A factory whose class list is empty builds every store as if there were no class.
- **Stated limits:**
  - a whole-map DAG read (`ScanProcessor`) of an ephemeral map still scans the durable backend until
    step 959-5b;
  - the Event Journal, an in-memory ring the CRDT service writes, still receives an ephemeral map's
    events until step 959-5a;
  - the statement is about the record store, not about which client path may write to the map
    (step 959-5a); no configuration makes a map ephemeral yet (step 959-9);
  - ephemeral memory has no bound of its own (step 959-8);
  - a `SYNC_INIT` of an ephemeral map is not refused yet, and against the durable Merkle index it
    would never converge; a live search of one would serve a stale set, as no search observer is
    attached. Both are refused in step 959-5b; no configuration reaches either.
- **Maintaining code:** `storage/factory.rs` — `with_ephemeral`, `data_store_of`, `data_store_for`,
  `get_or_create`, `scan_merged_batches`, `evictable_stores`; `storage/eviction_orchestrator.rs` —
  `tick`; `bootstrap.rs` — `ephemeral_observer_factories`, `build_services`; `service/expiry.rs` —
  `begin_cycle`.
- **Enforcing test:** `tg_eph_001_ephemeral_write_touches_no_durable_surface`,
  `tg_eph_001_a_full_write_behind_does_not_refuse_it`,
  `tg_eph_001_only_ephemeral_observers_attach`, `tg_eph_001_merged_scan_emits_residents_only`,
  `tg_eph_001_null_backend_keeps_durable_maps_evictable`,
  `tg_eph_001_default_config_changes_nothing`,
  `tg_eph_001_with_ephemeral_refuses_a_factory_in_use` (`storage/factory.rs`),
  `tg_eph_001_orchestrator_excludes_ephemeral_cost` (`storage/eviction_orchestrator.rs`),
  `tg_eph_001_production_observer_list` (`bootstrap.rs`),
  `tg_eph_001_sweep_passes_over_ephemeral_maps` (`service/expiry.rs`).
- **Violation consequence:** an in-memory update pays a WAL append and a store write, ephemeral data
  reaches a durable tier, or ephemeral memory pushes durable records out.
- **Discovered by:** TODO-959 (SPEC-413, SPEC-436).
- **Status:** decided, **enforced** (record store; no configuration reaches it yet).

### TG-EPH-002: A map's storage class is a pure function of its name, the list and tenancy, and a start that would make a durable map ephemeral is refused

- **Scope:** `StorageClassResolver`, and the start of a node that is given a class list.
- **Statement (class):** a map is durable unless all of these hold: the pattern list is not empty; the store
  would not refuse the name (`MapNameViolation::refused_by_store`; a name that is only too long
  passes); the name is not reserved (`is_reserved_map_name`); with tenancy on, the name splits at its
  first `.` into a valid tenant (`check_tenant`) and a non-empty rest that is not reserved; and some
  pattern matches the name — with tenancy on, that rest — under the policy glob (`glob_matches`).
  `matching_pattern` is the first match in sorted order. `parse` trims each comma-separated item and
  refuses, naming it, an item that is empty, holds a brace or a control character, or is refused by
  `validate_pattern`. `hash` is `None` without a pattern, else the first 16 bytes, in lowercase hex,
  of SHA-256 over `"tg-storage-class-v1\n"` and the sorted, de-duplicated patterns joined by
  `"\n"`.
- **Statement (start):** with a non-empty list the start is refused when a name below resolves
  ephemeral. It exits 1 before it accepts a connection, with one `ERROR` log line and one stderr line,
  `Error: storage class: refusing to start: …`, that names the map and its pattern
  (`StorageClassRefusal`):
  - before the WAL is opened or its directory touched: a map the durable store lists (the smallest
    by bytes; a registry that cannot be listed refuses too), then a map of a persisted vector index
    descriptor;
  - between the WAL open and the recovery: the map of an un-applied WAL frame of any kind, put, remove
    or OR delta. No frame of any map has been replayed and no watermark moved. A frame at or below its
    partition's watermark does not refuse;
  - before any service is spawned: a map of `TOPGUN_VECTOR_MAPS` while an embedding provider is
    configured.

  After any refusal a start without the pattern serves every durable write the node held. With an
  empty list the store's registry is not read (tested); the WAL pre-read and the descriptor read are
  skipped by the same empty-list guard in `WalBootstrap::open_over_store` and in `serve`.
- **Stated limits:**
  - no configuration reaches it: the binary gives its start-up code no list (step 959-9), so the
    refusals are shown on that code in the test build of the same crate; a list in cluster mode is
    not refused yet (step 959-9);
  - the client listener is bound before all of them. The store open has run before the first — it may
    have created the data directory and the marker file, migrated an older store, re-wrapped the
    keyring or run a seal or unseal pass, and RocksDB writes at every open — and
    `WalWriter::open_over_store` before the WAL check (the watermark import, `wal-collected`, the
    sidecars, a torn tail, the log stream, the collection task);
  - a map that holds only backup rows is not listed, so it is accepted; its rows are left alone
    (`TG-EPH-001`);
  - the registry forgets no single map (`TG-ENG-005`), so a name is freed only by a tenant drop. Ways
    out: for a listed map another name or pattern; for a WAL frame a start without the pattern and a
    `drained=true` stop, after which a put frame has registered its map (still refused) and a
    remove-only one has not, while a frame recovery holds at every start is refused at every start
    with the pattern; for a descriptor a start without the pattern and the removal of the index
    through the admin API, or an edit of the vector index list, whose path is on the start line
    (once an old list was copied into the data directory, the copy counts, not the old file); for
    `TOPGUN_VECTOR_MAPS` dropping the name;
  - a descriptor file that cannot be read or parsed loads as empty, as it does when the indexes are
    registered;
  - the hash does not cover the tenancy flag; a pattern that can never match is accepted.
- **Maintaining code:** `storage/ephemeral.rs` — `StorageClassResolver`, `tenant_local_name`,
  `StorageClassRefusal`; `storage/datastores/write_behind.rs` — `WalBootstrap::open_over_store`;
  `bootstrap.rs` — `build_services`; `bin/topgun_server.rs` — `serve`.
- **Enforcing test:** `tg_eph_002_resolver_tenant_local_and_reserved`,
  `tg_eph_002_names_the_store_refuses_are_durable`, `tg_eph_002_parse_refusals`,
  `tg_eph_002_hash_is_order_independent`, `tg_eph_002_refusal_lines`,
  `tg_eph_002_refuses_registry_map`, `tg_eph_002_an_unreadable_registry_refuses`,
  `tg_eph_002_an_empty_list_reads_nothing` (`storage/ephemeral.rs`);
  `tg_eph_002_refuses_wal_frame_before_replay`, `tg_eph_002_a_covered_frame_is_not_refused`,
  `tg_eph_002_backup_rows_are_left_alone` (`storage/ephemeral_tests.rs`);
  `tg_eph_002_boot_refuses_a_registry_map`, `tg_eph_002_boot_refuses_a_wal_frame`,
  `tg_eph_002_boot_refuses_a_vector_map`, `tg_eph_002_boot_refuses_after_the_redb_migration`,
  `tg_eph_002_boot_accepts_what_is_not_durable`, `tg_eph_002_boot_without_a_list_is_the_base`,
  `a_refused_vector_map_is_named_with_the_list_that_counts`
  (`bin/topgun_server/storage_class_boot_tests.rs`).
- **Violation consequence:** a server map or a durable map of one tenant kept in memory only, two
  nodes that resolve one name differently, or acknowledged durable writes hidden behind, or replayed
  into, a map that lives in memory only.
- **Discovered by:** TODO-959 (SPEC-413, SPEC-436).
- **Status:** decided, **enforced** (resolver and start; no configuration reaches it yet).

### TG-EPH-008: An ephemeral map is empty after a restart

- **Scope:** one node, across a drained stop and a start over the same directories.
- **Statement:** before the drain the WAL holds no frame of a map that resolves ephemeral; after it
  the store's map registry does not name the map; and after the next start the map holds no record,
  whether it still resolves ephemeral or is durable again.
- **Stated limits:** a WAL or a store that already holds the name is refused at the start
  (`TG-EPH-002`). The cluster form lands with TODO-850.
- **Maintaining code:** `storage/factory.rs` — `data_store_of`, `get_or_create`.
- **Enforcing test:** `tg_eph_008_nothing_in_wal_or_store`, `tg_eph_008_empty_after_restart`
  (`storage/ephemeral_tests.rs`, over RocksDB, the WAL and the write-behind store).
- **Violation consequence:** state of a departed owner reappears after a restart.
- **Discovered by:** TODO-959 (SPEC-413, SPEC-436).
- **Status:** decided, **enforced** (single node).

### TG-LOCK-001: A client believes it holds a named lock only from the server's grant until the lease ends

- **Scope:** `client.getLock(name)` of a client of **one** server, against `LockRegistry`
  (`packages/server-rust/src/service/domain/coordination_lock.rs`).
- **Statement:**
  (a) *Grant.* `lock()` resolves `true` only if the server granted this request and the lease has
  not ended. A refusal, any other answer, no answer within `ttl` + 5 s, a request that was not sent
  and a connection lost while waiting give `false`, the last two at once, and leave a lease the
  handle already holds as it is. A `ttl` that is not, rounded up, a safe integer above 0 gives
  `false` without a frame.
  (b) *One lease per name.* The lock manager keeps the newest lease of each name: its token and its
  end, the moment of sending plus `ttl` by `Date.now()`. The server starts the lease later, and does
  not extend it for a repeated request, which it answers with the same token; so a grant with the
  token already kept belongs to the lease already kept, and a grant that nobody waits for any more
  is kept as a lease that is over. The server handles every frame in a task of its own, so requests
  and answers can overtake each other. Therefore a new lease ends at the earliest end of all
  acquires of the name under way when its grant arrives; a grant with a lower token than a lease
  granted while its request was under way, or one that nobody waits for with a lower token than the
  kept lease, is no lock and changes nothing; and one that nobody waits for with the token kept ends
  that lease by its time.
  (c) *End.* A lease ends with its time, with a release, with a grant of another token, and with the
  connection (`handleConnectionLost`, `close()`, `resetConnection()`), which also forgets the
  tokens: they start again at 1 when the server restarts. `isLocked()` is `true` only while the
  handle's lease has not ended.
  (d) *Release.* `unlock()` sends a release only for a lease that runs or that ended by its time,
  so it cannot free a lock that another handle of the client took under the same token since.
- **Not claimed:** the end of a lease that the server opened for a request whose wait was over, until
  its answer arrives: a stalled server can handle that request just before the next one, which the
  client then dates from its own sending; that a write is made under the lock, since the server does not check locks on
  writes; exclusion between handles of one client, since the holder is the connection; exclusion
  across a restart of the server or between the nodes of a cluster; and, for a client connected to
  several nodes, that the loss of one is noticed: `isLocked()` then ends only with the time, a
  waiting request with its timer, and a first lock on another node can be refused for one `ttl`
  (TODO-1027). A client that was cut off notices it late, and a clock set back during the lease
  lengthens it.
- **Maintaining code:** `packages/client/src/sync/LockManager.ts`,
  `packages/client/src/DistributedLock.ts`; `SyncEngine.handleConnectionLost` and `closeConnection`.
- **Enforcing test:** `packages/client/src/__tests__/DistributedLock.test.ts` (the handle, the lock
  manager and the engine as they are, with a fake socket and clock: (a) to (d), answers out of order
  included);
  `tests/integration-rust/locks.test.ts` (two clients and the real server: refusal, and the name
  free again after a release, the time, a closed holder and a restart of the server).
- **Violation consequence:** two clients do the same work at once, each sure that it is alone.
- **Discovered by:** TODO-1066: the client took a refusal for a grant (SPEC-475).
- **Status:** decided, **enforced**.

### TG-CNT-001: What a client counts reaches the server and everyone who has the counter open, once

- **Scope:** `client.getPNCounter(name)` of clients of **one** server, against `CounterRegistry`
  (`packages/server-rust/src/service/domain/counter.rs`). A state is a total per writer id, for
  increments (`p`) and for decrements (`n`), and merging takes the higher total of each writer.
- **Statement:**
  (a) *Wire.* Counter frames carry `{p, n}` both ways, as the schema and the server name them.
  (b) *Sending.* A change sends the client's own totals after 50 ms, if there is a connection. On
  each new authenticated connection, also after `resetConnection()`, and when a handle is created,
  the client asks for each open counter, which also subscribes it. An answer is met with the entries
  that are higher here, if there are any; an update never is, or two clients could go on answering
  each other. One counter whose request cannot be sent keeps neither the others nor the restore of
  the connection from going on.
  (c) *One writer per id.* Each `TopGunClient` counts under a random id of its own, never under the
  configured `nodeId` and never stored. Totals of earlier sessions stay in the state under their ids.
  (d) *Storage.* A store step reads the stored entry, merges it and writes the result; at most one
  runs per counter, and a change during it causes one more. If the read fails, the step writes
  nothing, because the entry may hold counts that only the storage has; the next change, or the next
  state from the server, tries again. A read that brings a higher entry causes a new request, so the
  answer to it brings the entry to the server.
  So while both permissions are given and the server takes the frames, every count known to a client
  with the counter open is on the server after its next connection, and none is counted twice,
  however often it is sent.
- **Not claimed:** a count that survives a restart of the server without a client that knows it, opens
  the counter again and may write it (counters are kept in memory); one count over the nodes of a
  cluster; a refused change that leaves the local value; counts of 2.x devices that shared a
  configured `nodeId`, of which only the highest total arrives. Two tabs that store within the same
  few milliseconds can overwrite each other: only the next store step of the tab whose counts were
  overwritten, or its sync, heals that, and they are lost if that tab closes first. While the entry
  cannot be read, the counts of the session are not stored on the device. An entry that stays
  unreadable, such as one first written under a wrong passphrase, is never replaced: that counter is
  then not stored on the device any more (TODO-1243). A request or a push that
  the server refuses, as above the op rate, is not repeated on the same connection: what it was for
  waits for the next change or connection. A push above 2 MB, at about 35 000 entries, is not sent
  (TODO-1214). A counter opened again after its `dispose()` gets no updates and asks for nothing on a
  connect: what it counted offline goes with its next change or the next page load (TODO-1215).
- **Maintaining code:** `packages/client/src/PNCounterHandle.ts`,
  `packages/client/src/sync/CounterManager.ts`; `SyncEngine.handleAuthAck` (the request on connect);
  `TopGunClient.getPNCounter` (the writer id).
- **Enforcing test:** `packages/client/src/__tests__/PNCounterHandle.test.ts` (the client as it is,
  with a fake socket, storage and clock: (b) to (d));
  `tests/integration-rust/counters.test.ts` (clients and the real server: a live change, changes made
  offline, a restart of the server, two tabs with one storage, a user who may only read);
  `tests/integration-rust/wire-contract.test.ts` ((a)).
- **Violation consequence:** counts stay on a device, are lost, or differ between clients for good.
- **Discovered by:** TODO-1211: client and server named the fields of the state differently
  (SPEC-475).
- **Status:** decided, **enforced**.
