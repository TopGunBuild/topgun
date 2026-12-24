//! End-to-end proof of the OR-Map tombstone no-resurrection invariant.
//!
//! The canonical invariant — *a removed value is never resurrected for a known
//! monotone client* — holds IFF BOTH sides are wired: the PRUNE side (a lagging
//! but still-tracked replica pins the epoch so the tombstone is never dropped)
//! AND the RE-ADMISSION side (a forgotten client past retention is gated out of
//! the push path). These tests exercise exactly the "one side alone is
//! insufficient" property.
//!
//! The proof rides `ORMapPushDiff` (the push path preserves the inbound tag
//! verbatim). An op-path `OR_ADD` keeps the client's tag too (TG-OR-009) but
//! carries no forgotten-client gate: its replays after a remove and after a
//! prune are proven separately, in `op_path_replay` at the end of this file.
//!
//! Living under the `sim` module so `pnpm test:sim` runs the forgotten-client and
//! interleaved-prune (TOCTOU) fault-injection scenarios; the gate/merge handlers
//! are driven directly because the multi-node `SimCluster` harness has no raw
//! `ORMapPushDiff` sender (it only carries op-path writes + Merkle sync).

#[cfg(test)]
mod tests {
    use crate::storage::key_writer::KeyWriteToken;
    use std::sync::Arc;

    use tower::ServiceExt;

    use topgun_core::hlc::Timestamp;
    use topgun_core::messages::{
        Message, ORMapEntry, ORMapPushDiff, ORMapPushDiffPayload, ORMapSyncInit,
    };
    use topgun_core::types::Value;
    use topgun_core::{hash_to_partition, ORMapRecord as WireOrRecord};

    use metrics_exporter_prometheus::{PrometheusBuilder, PrometheusHandle, PrometheusRecorder};

    use crate::network::config::ConnectionConfig;
    use crate::network::connection::{ConnectionId, ConnectionKind, ConnectionRegistry};
    use crate::network::device_identity::frontier_client_id;
    use crate::reclamation_registry::{
        ClaimScope, ReclamationBoundary, ReclamationRegistry,
        METRIC_RECLAMATION_CLAIMS_REJECTED_BELOW_EXECUTED_TOTAL,
    };
    use crate::service::domain::crdt::prune_epoch_tombstones;
    use crate::service::domain::key_writer::KeyWriterRegistry;
    use crate::service::domain::sync::SyncService;
    use crate::service::operation::{
        service_names, Operation, OperationContext, OperationResponse,
    };
    use crate::storage::merkle_sync::MerkleSyncManager;
    use crate::storage::record::{OrMapEntry, RecordValue};
    use crate::storage::{CallerProvenance, NullDataStore, RecordStoreFactory, StorageConfig};
    use crate::tombstone_frontier::{ClientId, Epoch};
    use crate::tombstone_frontier_impl::{TombstoneFrontier, TombstoneRef};

    // ------------------------------------------------------------------
    // Harness (mirrors the gated SyncService setup used by the sync-path
    // tests; the `sim` module cannot import their `#[cfg(test)]` private
    // helpers, so it reconstructs the minimal scaffold here and also hands
    // back the shared `KeyWriterRegistry` for the interleaved-prune test).
    // ------------------------------------------------------------------

    fn make_timestamp() -> Timestamp {
        Timestamp {
            millis: 1_700_000_000_000,
            counter: 0,
            node_id: "node-1".to_string(),
        }
    }

    fn make_ctx() -> OperationContext {
        OperationContext::new(1, service_names::SYNC, make_timestamp(), 5000)
    }

    fn make_ctx_conn(conn: ConnectionId) -> OperationContext {
        let mut ctx = make_ctx();
        ctx.connection_id = Some(conn);
        ctx
    }

    fn make_factory() -> Arc<RecordStoreFactory> {
        Arc::new(RecordStoreFactory::new(
            StorageConfig::default(),
            Arc::new(NullDataStore),
            Vec::new(),
        ))
    }

    type GatedSync = (
        Arc<SyncService>,
        Arc<RecordStoreFactory>,
        Arc<TombstoneFrontier>,
        Arc<ConnectionRegistry>,
        Arc<KeyWriterRegistry>,
    );

    /// A `SyncService` wired with a frontier + per-key writer + the shared
    /// connection registry (so `resolve_client_id` can find a device-bound
    /// identity). Returns the writer too, for the interleaved-prune sweep.
    fn gated_sync() -> GatedSync {
        let factory = make_factory();
        let frontier = Arc::new(TombstoneFrontier::new(None));
        frontier.set_epoch_width(1); // one epoch per stamp, for precise control
        let key_writer = Arc::new(KeyWriterRegistry::new());
        let registry = Arc::new(ConnectionRegistry::new());
        let svc = Arc::new(
            SyncService::new(
                Arc::new(MerkleSyncManager::default()),
                Arc::clone(&factory),
                Arc::clone(&registry),
                Arc::new(crate::service::domain::query::QueryRegistry::new()),
            )
            .with_frontier(Arc::clone(&frontier), Arc::clone(&key_writer)),
        );
        (svc, factory, frontier, registry, key_writer)
    }

    /// Register a client connection bound to `device_id` (no principal → the
    /// `NO_AUTH` sentinel), returning its `ConnectionId` and the `ClientId` the
    /// gate derives for it.
    async fn register_device(
        reg: &ConnectionRegistry,
        device_id: &str,
    ) -> (ConnectionId, ClientId) {
        let (handle, _rx) = reg.register(ConnectionKind::Client, &ConnectionConfig::default());
        handle.metadata.write().await.device_id = Some(device_id.to_string());
        let client = frontier_client_id(None, device_id);
        // As the server binds a device: the newest connection owns it.
        reg.claim_device_ownership(client.clone(), handle.id);
        (handle.id, client)
    }

    fn wire_record(tag: &str) -> WireOrRecord<rmpv::Value> {
        WireOrRecord {
            value: rmpv::Value::Integer(1.into()),
            timestamp: make_timestamp(),
            tag: tag.to_string(),
            ttl_ms: None,
        }
    }

    /// A push-diff carrying arbitrary records + tombstones for one key.
    fn push_entry(
        ctx: OperationContext,
        map: &str,
        key: &str,
        records: &[&str],
        tombstones: &[&str],
    ) -> Operation {
        Operation::ORMapPushDiff {
            ctx,
            payload: ORMapPushDiff {
                payload: ORMapPushDiffPayload {
                    map_name: map.to_string(),
                    entries: vec![ORMapEntry {
                        key: key.to_string(),
                        records: records.iter().copied().map(wire_record).collect(),
                        tombstones: tombstones.iter().copied().map(String::from).collect(),
                    }],
                },
            },
        }
    }

    async fn seed_or_map(
        factory: &RecordStoreFactory,
        map: &str,
        key: &str,
        records: &[&str],
        tombstones: &[&str],
    ) {
        let store = factory.get_or_create(map, hash_to_partition(key));
        store
            .put(
                &KeyWriteToken::for_test(store.name(), key),
                key,
                RecordValue::OrMap {
                    records: records
                        .iter()
                        .map(|t| OrMapEntry {
                            value: Value::Int(1),
                            tag: (*t).to_string(),
                            timestamp: make_timestamp(),
                            ttl_ms: None,
                        })
                        .collect(),
                    tombstones: tombstones.iter().copied().map(String::from).collect(),
                },
                CallerProvenance::CrdtMerge,
            )
            .await
            .unwrap();
    }

    /// Reads back `(live tags, tombstones)` for a key.
    async fn stored_or_map(
        factory: &RecordStoreFactory,
        map: &str,
        key: &str,
    ) -> (Vec<String>, Vec<String>) {
        let store = factory.get_or_create(map, hash_to_partition(key));
        match store.get(key, false).await.unwrap().map(|r| r.value) {
            Some(RecordValue::OrMap {
                records,
                tombstones,
            }) => (records.into_iter().map(|e| e.tag).collect(), tombstones),
            Some(RecordValue::OrTombstones { tags }) => (Vec::new(), tags),
            _ => (Vec::new(), Vec::new()),
        }
    }

    /// Track a client as an admitted, non-forgotten replica at `cursor`.
    async fn track_client(
        frontier: &TombstoneFrontier,
        client: &ClientId,
        conn: ConnectionId,
        cursor: u64,
    ) {
        frontier.set_delivered(conn, 100);
        assert!(
            frontier.confirm_apply_ack(client, cursor, conn).await,
            "cursor advance should succeed"
        );
    }

    // ==================================================================
    // R8(a) — lagging-but-known replica: prune-safe, merge suppresses the
    // re-pushed removed tag, the rest of the union is admitted normally.
    // ==================================================================

    /// A still-tracked (lagging-but-known) replica re-pushes an already-removed
    /// tag together with a fresh live add. The removed tag stays suppressed by
    /// remove-wins carry-tombstone merge; the live add and the tombstone union
    /// are admitted normally. No resurrection.
    #[tokio::test]
    async fn lagging_known_replica_repush_suppressed_union_admitted() {
        let (svc, factory, frontier, registry, _kw) = gated_sync();
        let (conn, client) = register_device(&registry, "dev-lagging").await;
        let (map, key) = ("omap", "k1");

        // Server already removed R1 (its tombstone is still present — the lagging
        // replica pins the epoch, so it was never pruned).
        seed_or_map(&factory, map, key, &[], &["R1"]).await;
        frontier.stamp_tombstone(map, key, "R1"); // current_epoch = 1
        track_client(&frontier, &client, conn, 1).await;
        frontier.set_durable_epoch_watermark(1000); // protection active
        assert!(
            !frontier.is_forgotten(&client),
            "lagging replica is still known"
        );

        // Re-push the removed R1 (stale) + a genuinely new live add R2, carrying
        // the tombstone union {R1, R9}.
        Arc::clone(&svc)
            .oneshot(push_entry(
                make_ctx_conn(conn),
                map,
                key,
                &["R1", "R2"],
                &["R1", "R9"],
            ))
            .await
            .expect("ack");

        let (live, tombs) = stored_or_map(&factory, map, key).await;
        assert!(
            !live.contains(&"R1".to_string()),
            "removed tag stays suppressed by remove-wins carry-tombstone merge"
        );
        assert!(
            live.contains(&"R2".to_string()),
            "the genuinely new live add is admitted"
        );
        assert!(
            tombs.contains(&"R9".to_string()) && tombs.contains(&"R1".to_string()),
            "pushed tombstone union is admitted normally"
        );
    }

    // ==================================================================
    // R8(b) — the two-path proof: after the tombstone is pruned, only the
    // RE-ADMISSION gate prevents a forgotten client from resurrecting it.
    // ==================================================================

    /// Two-path proof. The server has pruned the tombstone (the client was
    /// forgotten past retention, so nothing pins the epoch). A forgotten client
    /// returns and pushes the stale record:
    ///   • WITHOUT the gate (dark) → the add merges → **resurrection** (the
    ///     documented degradation the gate exists to prevent).
    ///   • WITH the gate armed → the forgotten push is rejected before merge →
    ///     no resurrection.
    #[tokio::test]
    async fn forgotten_client_resurrects_dark_gate_blocks_armed() {
        let (map, key) = ("omap", "k1");

        // --- DARK: protection inactive (watermark 0). ---
        {
            let (svc, factory, frontier, registry, _kw) = gated_sync();
            let (conn, _client) = register_device(&registry, "dev-forgotten").await;

            // R1 was observed and then REMOVED — while its tombstone is present it
            // suppresses any re-add via remove-wins carry-tombstone merge (the
            // `lagging_known_replica_*` sibling proves that leg directly).
            seed_or_map(&factory, map, key, &[], &["R1"]).await;
            frontier.stamp_tombstone(map, key, "R1"); // current_epoch = 1
            assert!(
                stored_or_map(&factory, map, key)
                    .await
                    .1
                    .contains(&"R1".to_string()),
                "precondition: R1's removal tombstone is present"
            );

            // The forgotten client fell past retention, so nothing pins epoch 1 and
            // R1's tombstone is GC'd. Model the completed prune as the resulting
            // empty key. (In production a pruned key only exists once the durable-
            // epoch watermark is set, which ALSO arms the gate — so this pruned-yet-
            // dark state is a deliberate counterfactual isolating the degradation the
            // watermark coupling prevents.)
            seed_or_map(&factory, map, key, &[], &[]).await;

            // The forgotten client returns and re-pushes the removed R1.
            Arc::clone(&svc)
                .oneshot(push_entry(make_ctx_conn(conn), map, key, &["R1"], &[]))
                .await
                .expect("ack");
            let (live, _t) = stored_or_map(&factory, map, key).await;
            assert!(
                live.contains(&"R1".to_string()),
                "ABSENT the gate, a forgotten client's stale push resurrects the removed-then-pruned value (documented degradation)"
            );
        }

        // --- ARMED: protection active (watermark > 0). ---
        {
            let (svc, factory, frontier, registry, _kw) = gated_sync();
            let (conn, client) = register_device(&registry, "dev-forgotten").await;
            seed_or_map(&factory, map, key, &[], &[]).await;
            frontier.stamp_tombstone(map, "seed", "seed-tag"); // current_epoch = 1
            frontier.set_durable_epoch_watermark(1000); // protection active
            assert!(
                frontier.is_forgotten(&client),
                "untracked client is forgotten"
            );
            Arc::clone(&svc)
                .oneshot(push_entry(make_ctx_conn(conn), map, key, &["R1"], &[]))
                .await
                .expect("ack");
            let (live, _t) = stored_or_map(&factory, map, key).await;
            assert!(
                !live.contains(&"R1".to_string()),
                "WITH the gate, the forgotten push is rejected before merge — no resurrection"
            );
        }
    }

    // ==================================================================
    // R8(c) — gate-input stability: a gated client's Merkle round-trip must not
    // advance the `delivered(conn)` admission input the push gate reads.
    // ==================================================================

    fn merkle_req(conn: ConnectionId, map: &str) -> Operation {
        use topgun_core::messages::{ORMapMerkleReqBucket, ORMapMerkleReqBucketPayload};
        Operation::ORMapMerkleReqBucket {
            ctx: make_ctx_conn(conn),
            payload: ORMapMerkleReqBucket {
                payload: ORMapMerkleReqBucketPayload {
                    map_name: map.to_string(),
                    path: String::new(),
                },
            },
        }
    }

    /// A forgotten/gated client performs a Merkle round-trip (the handler that
    /// eagerly advances `delivered` for a NON-gated client) and then sends a
    /// stale push. The round-trip must NOT advance `delivered(conn)`, so the
    /// push gate still rejects.
    #[tokio::test]
    async fn merkle_roundtrip_does_not_advance_gated_delivered_push_still_rejected() {
        let (svc, factory, frontier, registry, _kw) = gated_sync();
        let (conn, _client) = register_device(&registry, "dev-forgotten").await;
        let (map, key) = ("omap", "k1");
        seed_or_map(&factory, map, key, &[], &[]).await;
        frontier.stamp_tombstone(map, "seed", "seed-tag"); // current_epoch = 1
        frontier.set_durable_epoch_watermark(1000); // protection active

        assert_eq!(
            frontier.delivered(conn),
            0,
            "gated client starts un-admitted"
        );
        // Merkle round-trip — eager `set_delivered` is suppressed for a gated conn.
        Arc::clone(&svc)
            .oneshot(merkle_req(conn, map))
            .await
            .expect("buckets");
        assert_eq!(
            frontier.delivered(conn),
            0,
            "the gated client's Merkle round-trip must NOT advance its delivered() admission input"
        );

        // The stale push therefore still fails the gate.
        Arc::clone(&svc)
            .oneshot(push_entry(make_ctx_conn(conn), map, key, &["R1"], &[]))
            .await
            .expect("ack");
        let (live, _t) = stored_or_map(&factory, map, key).await;
        assert!(
            !live.contains(&"R1".to_string()),
            "stale push still rejected after the Merkle round-trip"
        );
    }

    /// Reused-connection variant: the SAME socket completes a HEALTHY round
    /// (`delivered > 0`, push admitted), then issues a REGRESSED sync-init. The
    /// gated routing resets `delivered(conn)` to 0; a subsequent Merkle
    /// round-trip does not re-advance it, and a stale push is rejected — the
    /// stale admitted signal cannot be reused.
    #[tokio::test]
    async fn reused_connection_regressed_then_stale_push_rejected() {
        let (svc, factory, frontier, registry, _kw) = gated_sync();
        let (conn, client) = register_device(&registry, "dev-reused").await;
        let map = "omap";
        frontier.stamp_tombstone(map, "seed", "seed-tag"); // current_epoch = 1
        track_client(&frontier, &client, conn, 1).await; // healthy round on THIS conn
        frontier.set_durable_epoch_watermark(1000); // protection active

        // Precondition: while healthy (delivered > 0), a push IS admitted.
        Arc::clone(&svc)
            .oneshot(push_entry(make_ctx_conn(conn), map, "k_pre", &["R0"], &[]))
            .await
            .expect("ack");
        assert!(
            stored_or_map(&factory, map, "k_pre")
                .await
                .0
                .contains(&"R0".to_string()),
            "healthy admitted connection's push is stored (precondition)"
        );

        // Regressed sync-init on the reused socket resets the admitted signal.
        let resp = Arc::clone(&svc)
            .oneshot(Operation::ORMapSyncInit {
                ctx: make_ctx_conn(conn),
                payload: ORMapSyncInit {
                    map_name: map.to_string(),
                    root_hash: 0,
                    bucket_hashes: std::collections::HashMap::new(),
                    last_sync_timestamp: None,
                    claimed_epoch: Some(0), // below the stored cursor → regressed
                },
            })
            .await
            .expect("root");
        assert!(
            matches!(resp, OperationResponse::Message(ref m) if matches!(**m, Message::ORMapSyncRespRoot(_))),
            "regressed replica routed to a resync root"
        );
        assert_eq!(
            frontier.delivered(conn),
            0,
            "regressed sync-init resets the reused connection's delivered() to 0"
        );

        // Merkle round-trip does not re-advance the now-gated delivered input.
        Arc::clone(&svc)
            .oneshot(merkle_req(conn, map))
            .await
            .expect("buckets");
        assert_eq!(
            frontier.delivered(conn),
            0,
            "gated Merkle round-trip does not re-admit"
        );

        // A fresh stale push on the reused socket is now rejected.
        Arc::clone(&svc)
            .oneshot(push_entry(make_ctx_conn(conn), map, "k_post", &["R1"], &[]))
            .await
            .expect("ack");
        assert!(
            !stored_or_map(&factory, map, "k_post")
                .await
                .0
                .contains(&"R1".to_string()),
            "stale push on the reused (now un-admitted) connection is rejected"
        );
    }

    // ==================================================================
    // R8(f) — the Merkle handlers are read-only w.r.t. stored OR value state.
    // ==================================================================

    /// A Merkle round-trip (dark: watermark 0 → no prune) must not mutate the
    /// stored records/tombstones for any key — it is a read-only surface, not a
    /// second inbound admission path.
    #[tokio::test]
    async fn merkle_roundtrip_is_readonly_wrt_or_value_state() {
        let (svc, factory, _frontier, registry, _kw) = gated_sync();
        let (conn, _client) = register_device(&registry, "dev-reader").await;
        let (map, key) = ("omap", "k1");
        seed_or_map(&factory, map, key, &["R1"], &["T1"]).await;

        let before = stored_or_map(&factory, map, key).await;
        Arc::clone(&svc)
            .oneshot(merkle_req(conn, map))
            .await
            .expect("buckets");
        {
            use topgun_core::messages::{ORMapDiffRequest, ORMapDiffRequestPayload};
            Arc::clone(&svc)
                .oneshot(Operation::ORMapDiffRequest {
                    ctx: make_ctx_conn(conn),
                    payload: ORMapDiffRequest {
                        payload: ORMapDiffRequestPayload {
                            map_name: map.to_string(),
                            keys: vec![key.to_string()],
                        },
                    },
                })
                .await
                .expect("diff");
        }
        let after = stored_or_map(&factory, map, key).await;
        assert_eq!(
            before, after,
            "Merkle handlers never mutate stored OR value state"
        );
    }

    // ==================================================================
    // AC6 — TOCTOU: an interleaved prune sweep during the gate→commit window
    // never resurrects. The per-key single writer serializes push-commit and
    // prune, and the gate-time not-forgotten decision is re-checked at commit.
    // ==================================================================

    /// Fault injection: a prune sweep runs concurrently with an admitted push
    /// carrying an already-removed tag. Across every interleaving the removed
    /// tag is never resurrected — the shared per-key writer serializes the
    /// push's gate→commit span against the prune drain.
    #[tokio::test(flavor = "multi_thread")]
    async fn interleaved_prune_during_push_never_resurrects() {
        // Decision-neutral capture of what this round's sweep DECIDED, aggregated across the
        // rounds and printed once at the end as `fixture | epochs drained | tags dropped`. This
        // fixture is reachable from no test outside this file (the whole `sim` tree is behind the
        // `simulation` feature), so it renders its own corpus row rather than being re-run by a
        // shared capture helper. It reads and counts — it changes no prune decision.
        let mut epoch_exits = 0u64;
        let mut old_tag_dropped = 0u64;
        for round in 0..64u64 {
            let (svc, factory, frontier, registry, key_writer) = gated_sync();
            let (conn, client) = register_device(&registry, "dev-toctou").await;
            let (map, key) = ("omap", "k1");

            // The key already holds a live record R2 and an OLD removed tag
            // `T_old` (epoch 1) the sweep is eligible to drop once the fleet
            // cursor moves strictly past it.
            seed_or_map(&factory, map, key, &["R2"], &["T_old"]).await;
            frontier.stamp_tombstone(map, key, "T_old"); // epoch 1 (this key)
            frontier.stamp_tombstone(map, "other", "T2"); // epoch 2, unrelated key
            track_client(&frontier, &client, conn, 2).await; // LWM 2 > epoch 1 → eligible
            frontier.set_durable_epoch_watermark(1000); // protection active
            assert!(
                frontier.is_epoch_prune_eligible(1),
                "epoch 1 is prune-eligible"
            );

            // Race, started simultaneously, both mutating THIS key's OR-Map state:
            //   (A) an admitted push that unions in a NEW tombstone `R1` (and a
            //       suppressed R1 record), and
            //   (B) the prune sweep that drops `T_old`.
            // Both take the per-key single writer. Serialization must yield
            // exactly {R2 live, tombstones = [R1]} — a torn read would either lose
            // the prune (T_old survives) or lose the push's union (R1 missing).
            let barrier = Arc::new(std::sync::Barrier::new(2));
            let push_svc = Arc::clone(&svc);
            let bp = Arc::clone(&barrier);
            let push = tokio::spawn(async move {
                bp.wait();
                push_svc
                    .oneshot(push_entry(make_ctx_conn(conn), map, key, &["R1"], &["R1"]))
                    .await
                    .expect("ack");
            });
            let (pf, pfac, pkw, bq) = (
                Arc::clone(&frontier),
                Arc::clone(&factory),
                Arc::clone(&key_writer),
                Arc::clone(&barrier),
            );
            let prune = tokio::spawn(async move {
                bq.wait();
                prune_epoch_tombstones(&pf, &pfac, &pkw).await;
            });
            let _ = tokio::join!(push, prune);

            let (mut live, mut tombs) = stored_or_map(&factory, map, key).await;
            live.sort();
            tombs.sort();
            // Read the decision BEFORE the assertions, so the captured cells describe what the
            // sweep did rather than what this round was expected to do.
            epoch_exits += frontier.index_conservation_snapshot().epochs_exited_total;
            if !tombs.iter().any(|t| t == "T_old") {
                old_tag_dropped += 1;
            }
            assert_eq!(
                live,
                vec!["R2".to_string()],
                "round {round}: the pre-existing live record survives; R1 stays suppressed (no resurrection)"
            );
            assert_eq!(
                tombs,
                vec!["R1".to_string()],
                "round {round}: per-key writer serialized commit vs prune — T_old pruned AND the pushed union survived (no lost update)"
            );
        }
        println!(
            "PRUNE-DECISION | interleaved_prune_during_push_never_resurrects | \
             epochs=[{epoch_exits} exits/64 rounds] | tags=[T_old dropped in {old_tag_dropped}/64]"
        );
    }

    // ==================================================================
    // Tier-1 deterministic discrimination — the fault-dimension arm
    // (R7.1/R7.1a, zero-cascade exemption shape 4). The per-epoch residency
    // ledger — not just the no-resurrection invariant `AC6` already proves —
    // must stay CORRECT under the SAME interleaved push/prune race: exactly
    // one attributed `DrainedByPrune` exit (never lost to a race-induced
    // `Unclassified`, never double-counted), and O-0's conservation identity
    // still holds. This is the fault surface the file actually reaches (see
    // the module doc's `SimCluster` bypass note) — the interleaving-fault
    // dimension, not a `SimNetwork` partition/delay/reorder, which this
    // file's own scaffold cannot drive.
    // ==================================================================

    /// PHASE 1 (this segment): the fault-dimension arm of the Tier-1
    /// harness. Under the same TOCTOU race
    /// `interleaved_prune_during_push_never_resurrects` proves data-safe,
    /// the residency ledger's own classification-relevant counters must be
    /// UNPERTURBED: the raced epoch is attributed `DrainedByPrune` exactly
    /// once, and O-0 holds over the resulting snapshot.
    ///
    /// PHASE 2 (reserved for a later segment, engaged only if R7.3(c)
    /// fires): the reproducing test itself, if the mechanism's siting rule
    /// lands it at the interleaving-fault boundary. Not present here — this
    /// fn carries ONLY the fault-dimension arm in this segment.
    ///
    /// This file's current contract permits new fns and module-scope helpers
    /// beside this one — it is counted against the increment that governs
    /// its scope, so a second phase, if it lands, may extend this fn's body
    /// or add a sibling fn, whichever the reproducing test's own shape
    /// calls for.
    ///
    /// This fn IS PD-F12's drive `D4` **TOCTOU RACE** — the fixture already in
    /// the file the frozen drive set cites by line. Its predicate is the
    /// AGGREGATE terms `index_conservation_snapshot()` already exposes:
    /// exactly one attributed drain, exactly one exit row, O-0 holds — proven
    /// on every one of the 64 interleavings below, never a lucky one (R4.2).
    /// `D4` is recorded at AGGREGATE granularity ONLY, and the reason is
    /// narrower than "both transports are thread-local" (C13) — that flat
    /// reading is wrong on the metrics half:
    ///
    /// - The `tracing` capture's BINDING is thread-local
    ///   (`subscriber::set_default`), so a prune spawned onto a worker thread
    ///   is invisible to it UNLESS that task's future carries the subscriber
    ///   with it (`with_subscriber`). `D4` does not carry one, and stays at
    ///   AGGREGATE granularity for exactly that reason; a leg that DOES carry
    ///   one reads the spawned drain's rows at line granularity.
    /// - The RECORDER binding is thread-local too, but `MetricsPruneRecorder`
    ///   resolves every metric handle ONCE, at construction, so an increment
    ///   issued from a spawned task still lands on the recorder that was bound
    ///   when the frontier was built. Metrics are therefore READABLE across a
    ///   spawn — which is why the raced-sweep arms below read a rendered
    ///   counter under a `multi_thread` runtime and get a real number rather
    ///   than an empty render.
    ///
    /// So the per-kind row-count gate R4.6 applies to (`D1`, `D2`, `D3`, `D5`)
    /// does NOT apply here, and this fn does not pretend otherwise by
    /// attempting a row-granularity capture it never arranged for. `D4` is
    /// OUTSIDE every D-T row's universe (Step 2's exclusion table): its prune
    /// runs in a spawned task on a `multi_thread` runtime carrying no
    /// subscriber, so its rows are unobservable here (C13, X21-d). The
    /// aggregate granularity is `D4`'s own terms — its predicate IS the
    /// aggregate conservation snapshot — not a consequence of metrics being
    /// unreadable.
    #[tokio::test(flavor = "multi_thread")]
    async fn prune_epoch_residency_discrimination_under_network_fault() {
        for round in 0..64u64 {
            // ---- PHASE 1: fault-dimension arm --------------------------
            let (svc, factory, frontier, registry, key_writer) = gated_sync();
            let (conn, client) = register_device(&registry, "dev-residency-toctou").await;
            let (map, key) = ("omap", "k1");

            // Same fixture shape as the sibling TOCTOU proof: a live record R2
            // and an old removed tag T_old (epoch 1) the sweep is eligible to
            // drop once the fleet cursor moves strictly past it.
            seed_or_map(&factory, map, key, &["R2"], &["T_old"]).await;
            frontier.stamp_tombstone(map, key, "T_old"); // epoch 1 (this key)
            frontier.stamp_tombstone(map, "other", "T2"); // epoch 2, rolls past epoch 1
            track_client(&frontier, &client, conn, 2).await; // LWM 2 > epoch 1 -> eligible
            frontier.set_durable_epoch_watermark(1000); // protection active
            assert!(
                frontier.is_epoch_prune_eligible(1),
                "round {round}: epoch 1 is prune-eligible"
            );
            let before = frontier.index_conservation_snapshot();

            // Race, started simultaneously, both touching THIS key's OR-Map
            // state: (A) an admitted push unioning in a NEW tombstone R1, and
            // (B) the prune sweep dropping T_old. The shared per-key writer
            // serializes the two — this proof checks the RESIDENCY LEDGER'S
            // OWN bookkeeping survives that serialization intact, not only
            // the stored value (which the sibling test already covers).
            let barrier = Arc::new(std::sync::Barrier::new(2));
            let push_svc = Arc::clone(&svc);
            let bp = Arc::clone(&barrier);
            let push = tokio::spawn(async move {
                bp.wait();
                push_svc
                    .oneshot(push_entry(make_ctx_conn(conn), map, key, &["R1"], &["R1"]))
                    .await
                    .expect("ack");
            });
            let (pf, pfac, pkw, bq) = (
                Arc::clone(&frontier),
                Arc::clone(&factory),
                Arc::clone(&key_writer),
                Arc::clone(&barrier),
            );
            let prune = tokio::spawn(async move {
                bq.wait();
                prune_epoch_tombstones(&pf, &pfac, &pkw).await;
            });
            let _ = tokio::join!(push, prune);

            let after = frontier.index_conservation_snapshot();
            assert_eq!(
                after.drained_refs_total,
                before.drained_refs_total + 1,
                "round {round}: exactly one attributed DrainedByPrune exit — \
                 never lost to a race-induced Unclassified, never double-counted"
            );
            assert_eq!(
                after.epochs_exited_total,
                before.epochs_exited_total + 1,
                "round {round}: exactly one exit row emitted across the race"
            );
            assert_eq!(
                after.stamped_refs_total + after.restored_refs_total
                    - after.drained_refs_total
                    - after.rebuild_cleared_refs_total,
                after.indexed_refs,
                "round {round}: O-0 must hold across the interleaved fault, got {after:?}"
            );

            let (mut live, mut tombs) = stored_or_map(&factory, map, key).await;
            live.sort();
            tombs.sort();
            assert_eq!(
                live,
                vec!["R2".to_string()],
                "round {round}: no resurrection under the race (AC6's own invariant, re-checked here)"
            );
            assert_eq!(
                tombs,
                vec!["R1".to_string()],
                "round {round}: T_old pruned AND the pushed union survived"
            );
        }
        // D4's own predicate (R4.3), recorded as a value: every one of the 64
        // rounds above asserted the aggregate identity holds (a violation on
        // any round would have already panicked that round's iteration, per
        // R4.4's "surfaced as the test's own failure message" shape) — so
        // reaching this line at all IS the recorded outcome.
        println!(
            "D4 TOCTOU RACE: REPRODUCED — aggregate index_conservation_snapshot() terms \
             (exactly one attributed drain, exactly one exit row, O-0) held across all \
             64 interleavings. Row-granularity terms are NOT observable here (C13, \
             X21-d): the prune runs in a tokio::spawn task on a multi_thread runtime, \
             so the thread-local tracing capture would see an empty capture rather than \
             a violation. NOT in a Decision-Table universe (Step 2's exclusion table)."
        );
    }

    // ==================================================================
    // PD-F12 — the frozen drive set `D1 … D5` (segment (a): the shared
    // `tracing` capture-layer helper plus `D1`–`D3`; `D4`, `D5` and the
    // Decision-Table evaluation are a separate, later segment).
    //
    // Each drive records its outcome as a VALUE (`REPRODUCED` /
    // `NOT-REPRODUCED`) plus the evaluated value of its OWN predicate
    // (R4.3) — no Decision-Table row or verdict is drawn here; that
    // evaluation ranges over the whole frozen drive set and is a separate,
    // later step.
    // ==================================================================

    const RESIDENCY_TARGET: &str = "topgun_server::tombstone_frontier::residency";
    const SETTLEMENT_TARGET: &str = "topgun_server::tombstone_frontier::settlement";

    /// Renders one captured event's fields as `name=value` pairs, of the
    /// `network/device_identity.rs:397-429` shape. `u64` and `bool` fields
    /// reach `record_debug` exactly like every other non-`&str` field —
    /// Debug and Display agree for both, so the rendered text is the same
    /// either way.
    struct RowFieldVisitor(String);

    impl tracing::field::Visit for RowFieldVisitor {
        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            use std::fmt::Write as _;
            let _ = write!(self.0, "{}={value} ", field.name());
        }

        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            use std::fmt::Write as _;
            let _ = write!(self.0, "{}={value:?} ", field.name());
        }
    }

    /// Sink for [`RowFieldVisitor`]: one rendered line PER CAPTURED EVENT, a
    /// `Vec<String>`, never a single concatenated `String` (X21-d(iv)) —
    /// every drive below reads a SPECIFIC row's own fields off the capture,
    /// which a concatenated blob cannot individuate without inventing its
    /// own newline convention.
    #[derive(Clone)]
    struct RowCapture(Arc<std::sync::Mutex<Vec<String>>>);

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for RowCapture {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            let mut v = RowFieldVisitor(format!(" target={} ", event.metadata().target()));
            event.record(&mut v);
            self.0.lock().unwrap().push(v.0);
        }
    }

    /// Bind a `tracing` capture for the guard's lifetime and ALSO hand back the
    /// `Dispatch` it was built from, so the same sink can be carried into a
    /// spawned task.
    ///
    /// The binding `set_default` installs is **thread-local**, so a drive that
    /// reads rows off the guard alone must run on the capturing thread: a task
    /// spawned onto another worker is invisible to it, and a row-granularity
    /// assertion over such a task would read an empty capture instead of a
    /// violation (C13). Carrying the returned `Dispatch` into the spawned future
    /// with `WithSubscriber::with_subscriber` is what closes that gap — the
    /// subscriber travels with the task, and its rows reach this same sink.
    fn capture_tracing_rows_with_dispatch() -> (
        tracing::subscriber::DefaultGuard,
        tracing::Dispatch,
        Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        use tracing_subscriber::layer::SubscriberExt as _;
        let sink: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::registry().with(RowCapture(Arc::clone(&sink)));
        let dispatch = tracing::Dispatch::new(subscriber);
        let guard = tracing::dispatcher::set_default(&dispatch);
        (guard, dispatch, sink)
    }

    /// The thread-local half alone, for drives that run their prune on the
    /// capturing thread and therefore need no `Dispatch` to carry anywhere.
    fn capture_tracing_rows() -> (
        tracing::subscriber::DefaultGuard,
        Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        let (guard, _dispatch, sink) = capture_tracing_rows_with_dispatch();
        (guard, sink)
    }

    /// Whether `line` is a row on `target` carrying `kind = "kind"`.
    fn is_row(line: &str, target: &str, kind: &str) -> bool {
        line.contains(&format!(" target={target} ")) && line.contains(&format!(" kind={kind} "))
    }

    /// Read one field's rendered text out of a captured row.
    fn row_field<'a>(line: &'a str, name: &str) -> &'a str {
        let needle = format!(" {name}=");
        let start = line
            .find(&needle)
            .unwrap_or_else(|| panic!("field {name} is absent from row {line:?}"))
            + needle.len();
        line[start..].split(' ').next().unwrap_or("")
    }

    /// Read one `u64`-rendered field out of a captured row.
    fn row_u64(line: &str, name: &str) -> u64 {
        row_field(line, name)
            .parse()
            .unwrap_or_else(|e| panic!("field {name} did not render a u64 in {line:?}: {e}"))
    }

    /// Read one `bool`-rendered field out of a captured row.
    fn row_bool(line: &str, name: &str) -> bool {
        row_field(line, name)
            .parse()
            .unwrap_or_else(|e| panic!("field {name} did not render a bool in {line:?}: {e}"))
    }

    /// Rows on `target` whose `kind` field equals `kind`.
    fn rows_of_kind<'a>(rows: &'a [String], target: &str, kind: &str) -> Vec<&'a str> {
        rows.iter()
            .map(String::as_str)
            .filter(|l| is_row(l, target, kind))
            .collect()
    }

    /// Rows on `target` regardless of `kind` — for the settlement target,
    /// which carries no `kind` field at all (it is distinguished by target
    /// alone).
    fn rows_of_target<'a>(rows: &'a [String], target: &str) -> Vec<&'a str> {
        rows.iter()
            .map(String::as_str)
            .filter(|l| l.contains(&format!(" target={target} ")))
            .collect()
    }

    /// R4.6: the capture must be non-empty and carry the EXPECTED count of
    /// each row kind the caller is about to read, counted separately —
    /// `epoch_exit`, `settlement` and `prune_pass` — never silently short in
    /// any one kind. A drive that skipped this and read a short capture
    /// would report "no violation" on a term it never actually read; this
    /// turns that into a RED instead.
    fn assert_capture_shape(
        rows: &[String],
        expected_epoch_exit: usize,
        expected_settlement: usize,
        expected_prune_pass: usize,
    ) {
        assert!(
            !rows.is_empty(),
            "R4.6: the capture must be non-empty, got an empty capture"
        );
        let exit = rows_of_kind(rows, RESIDENCY_TARGET, "epoch_exit").len();
        assert_eq!(
            exit, expected_epoch_exit,
            "R4.6: expected {expected_epoch_exit} epoch_exit row(s); capture was:\n{rows:#?}"
        );
        let settlement = rows_of_target(rows, SETTLEMENT_TARGET).len();
        assert_eq!(
            settlement, expected_settlement,
            "R4.6: expected {expected_settlement} settlement row(s); capture was:\n{rows:#?}"
        );
        let pass = rows_of_kind(rows, RESIDENCY_TARGET, "prune_pass").len();
        assert_eq!(
            pass, expected_prune_pass,
            "R4.6: expected {expected_prune_pass} prune_pass row(s) — exactly once per \
             driven invocation; capture was:\n{rows:#?}"
        );
    }

    /// Split a capture into successive passes: every row strictly after the
    /// previous pass row up to and including its own pass row (Step 1's
    /// frozen "Pass individuation" rule — the pass row is always emitted
    /// last). Mirrors `service/domain/crdt.rs`'s `split_into_passes`, adapted
    /// to this file's per-event `Vec<String>` capture rather than a single
    /// concatenated string.
    fn split_into_passes(rows: &[String]) -> Vec<Vec<&str>> {
        let mut passes = Vec::new();
        let mut current = Vec::new();
        for line in rows {
            current.push(line.as_str());
            if is_row(line, RESIDENCY_TARGET, "prune_pass") {
                passes.push(std::mem::take(&mut current));
            }
        }
        passes
    }

    // ------------------------------------------------------------------
    // `D1` DIVERGENCE, `D2` POST-EXIT RESTORE, `D3` ABSENT-KEY.
    // ------------------------------------------------------------------

    /// `D1` **DIVERGENCE** — the sim-side twin of the lib's `S1` sanity row
    /// (`tombstone_frontier_impl.rs`'s
    /// `s1_pre_freeze_sanity_row_diverges_through_public_entry_points_only`).
    /// Stamps `N = 2` refs into epoch `e`, rolls past it, restores one EXTRA
    /// ref into `e` (index-only — the entry-side slot is untouched), then
    /// drives the drop through the public `prune_epoch_tombstones` entry
    /// point. NOT in a Decision-Table universe — this IS the Step-0
    /// discriminator (C12), not evidence about the prune.
    ///
    /// Its OWN predicate (R4.3): `R_obs == R_ent + 1` and
    /// `B_obs == B_att + len(extra.tag)` on `e`'s `DrainedByPrune` exit row.
    #[tokio::test]
    async fn d1_divergence_removed_observation_diverges_from_entry_attribution() {
        let (_svc, factory, frontier, registry, key_writer) = gated_sync();
        let (conn, client) = register_device(&registry, "dev-d1").await;
        let (map, key) = ("omap", "k1");
        frontier.set_epoch_width(2); // N = 2 stamps land in epoch 1

        frontier.stamp_tombstone(map, key, "TAG1"); // epoch 1: ref 1 of 2
        frontier.stamp_tombstone(map, key, "TAG2"); // epoch 1: ref 2 of 2
        frontier.stamp_tombstone(map, "k2", "TAG3"); // rolls past epoch 1: refs_at_entry = 2

        let extra = TombstoneRef {
            map: map.to_string(),
            key: key.to_string(),
            tag: "TAGX".to_string(),
        };
        // Index-only reinsert into the ALREADY-ENTRY-EMITTED epoch 1:
        // `epoch_tags[1]` grows to 3 refs while `epoch_slots[1]` (and so
        // `refs_at_entry`) is untouched — this IS the divergence mechanism
        // (C12).
        frontier.restore_tombstone_ref(1, extra.clone());

        track_client(&frontier, &client, conn, 2).await; // LWM 2 > epoch 1
        frontier.set_durable_epoch_watermark(1000);
        seed_or_map(&factory, map, key, &[], &["TAG1", "TAG2", "TAGX"]).await;

        let (guard, sink) = capture_tracing_rows();
        prune_epoch_tombstones(&frontier, &factory, &key_writer).await;
        drop(guard);
        let rows = sink.lock().unwrap().clone();

        // R4.6: exactly one drained epoch (1), so exactly one exit row, one
        // settlement row, and — a single explicit call — exactly one pass
        // row.
        assert_capture_shape(&rows, 1, 1, 1);

        let exit_row = rows_of_kind(&rows, RESIDENCY_TARGET, "epoch_exit")
            .into_iter()
            .find(|r| r.contains(" epoch=1 "))
            .expect("epoch 1's DrainedByPrune exit row must be present");
        assert!(
            exit_row.contains("exit_kind=DrainedByPrune"),
            "row: {exit_row}"
        );

        let r_obs = row_u64(exit_row, "removed_refs_observed");
        let r_ent = row_u64(exit_row, "refs_at_entry");
        let b_obs = row_u64(exit_row, "removed_bytes_observed");
        let b_att = row_u64(exit_row, "bytes_freed_attributed");
        let extra_len = extra.tag.len() as u64;

        // D1's OWN predicate (R4.3), recorded as a value rather than
        // asserted blindly: a failure here is a RESULT (NOT-REPRODUCED),
        // never a reason to weaken the assertion.
        assert_eq!(
            r_obs,
            r_ent + 1,
            "D1 predicate limb 1 (R_obs == R_ent + 1) must hold; row: {exit_row}"
        );
        assert_eq!(
            b_obs,
            b_att + extra_len,
            "D1 predicate limb 2 (B_obs == B_att + len(extra.tag)) must hold; row: {exit_row}"
        );
        println!(
            "D1 DIVERGENCE: REPRODUCED — R_obs={r_obs} R_ent={r_ent} B_obs={b_obs} \
             B_att={b_att} len(extra.tag)={extra_len}"
        );
    }

    /// `D2` **POST-EXIT RESTORE** — drains epoch `e` (its exit row fires,
    /// `epoch_slots[e]` retires for good), restores an EXTRA ref into that
    /// already-EXITED epoch, then re-drains. Confirms C10: a retired slot is
    /// never recreated, so the second drain's detection sweep (which walks
    /// `epoch_slots`, not `epoch_tags`) never sees `e` again, even though
    /// `e`'s restored ref is PHYSICALLY drained a second time. NOT in a
    /// Decision-Table universe.
    ///
    /// Its OWN predicate (R4.3): the SECOND drain's own pass removes
    /// `k > 0` refs with `Σ_e R_obs == 0` (no exit row for `e`) on that SAME
    /// pass.
    #[tokio::test]
    async fn d2_post_exit_restore_reappears_without_a_new_exit_row() {
        let (_svc, factory, frontier, registry, key_writer) = gated_sync();
        let (conn, client) = register_device(&registry, "dev-d2").await;
        let (map, key) = ("omap", "k1");
        frontier.set_epoch_width(1);
        frontier.stamp_tombstone(map, key, "TAG1"); // epoch 1
        frontier.stamp_tombstone(map, "k2", "TAG2"); // rolls past epoch 1

        track_client(&frontier, &client, conn, 2).await; // LWM 2 > epoch 1
        frontier.set_durable_epoch_watermark(1000);

        // FIRST drain: epoch 1 exits — its exit row fires and its
        // `epoch_slots` entry retires.
        let (guard1, sink1) = capture_tracing_rows();
        prune_epoch_tombstones(&frontier, &factory, &key_writer).await;
        drop(guard1);
        let first = sink1.lock().unwrap().clone();
        assert_capture_shape(&first, 1, 1, 1);
        let first_exit = rows_of_kind(&first, RESIDENCY_TARGET, "epoch_exit")
            .into_iter()
            .find(|r| r.contains(" epoch=1 "))
            .expect("epoch 1's first exit row must be present");
        assert!(
            first_exit.contains("exit_kind=DrainedByPrune"),
            "row: {first_exit}"
        );

        // Restore an EXTRA ref into the now-EXITED epoch 1 — index-only; the
        // retired slot is never recreated by a restore.
        let extra = TombstoneRef {
            map: map.to_string(),
            key: key.to_string(),
            tag: "TAGY".to_string(),
        };
        frontier.restore_tombstone_ref(1, extra);

        // SECOND drain, a fresh capture window.
        let (guard2, sink2) = capture_tracing_rows();
        prune_epoch_tombstones(&frontier, &factory, &key_writer).await;
        drop(guard2);
        let second = sink2.lock().unwrap().clone();

        // R4.6: no exit row for the retired epoch — settlement still fires
        // (it is keyed off the physically-drained refs, not off the retired
        // `epoch_slots` tracking) — and one pass row for this single
        // explicit call.
        assert_capture_shape(&second, 0, 1, 1);

        let pass_row = rows_of_kind(&second, RESIDENCY_TARGET, "prune_pass")
            .into_iter()
            .next()
            .expect("the second call's own pass row must be present");
        let k = row_u64(pass_row, "considered");
        let r_obs_sum: u64 = rows_of_kind(&second, RESIDENCY_TARGET, "epoch_exit")
            .iter()
            .map(|r| row_u64(r, "removed_refs_observed"))
            .sum();

        // D2's OWN predicate (R4.3).
        assert!(k > 0, "D2 predicate limb 1 (k > 0) must hold: k={k}");
        assert_eq!(
            r_obs_sum, 0,
            "D2 predicate limb 2 (Σ_e R_obs == 0) must hold on the second pass; \
             capture was:\n{second:#?}"
        );
        println!("D2 POST-EXIT RESTORE: REPRODUCED — k={k} sum_R_obs={r_obs_sum}");
    }

    /// `D3` **ABSENT-KEY** — stamps a tombstone for a key never written to
    /// the store, then drains. The considered ref takes the `Ok(None)` arm
    /// (`crdt.rs:1560-1563`): the drain is real (the index entry is gone,
    /// the exit row's attribution is genuine) but nothing was ever resident
    /// in storage to reclaim. Confirms C9. NOT in a Decision-Table universe.
    ///
    /// Its OWN predicate (R4.3): per-epoch `D_e == 0 ∧ F_e == 0` on the
    /// settlement row while `B_att > 0` on that SAME epoch's exit row.
    #[tokio::test]
    async fn d3_absent_key_settlement_shows_zero_reclaim_despite_positive_attribution() {
        let (_svc, factory, frontier, registry, key_writer) = gated_sync();
        let (conn, client) = register_device(&registry, "dev-d3").await;
        let (map, key) = ("omap", "never-written-k1");
        frontier.set_epoch_width(1);
        frontier.stamp_tombstone(map, key, "TAG1"); // epoch 1 — `key` is never seeded
        frontier.stamp_tombstone(map, "k2", "TAG2"); // rolls past epoch 1

        track_client(&frontier, &client, conn, 2).await; // LWM 2 > epoch 1
        frontier.set_durable_epoch_watermark(1000);
        // Deliberately no `seed_or_map` call: `key` never existed in the store.

        let (guard, sink) = capture_tracing_rows();
        prune_epoch_tombstones(&frontier, &factory, &key_writer).await;
        drop(guard);
        let rows = sink.lock().unwrap().clone();

        assert_capture_shape(&rows, 1, 1, 1);

        let exit_row = rows_of_kind(&rows, RESIDENCY_TARGET, "epoch_exit")
            .into_iter()
            .find(|r| r.contains(" epoch=1 "))
            .expect("epoch 1's DrainedByPrune exit row must be present");
        assert!(
            exit_row.contains("exit_kind=DrainedByPrune"),
            "row: {exit_row}"
        );
        let b_att = row_u64(exit_row, "bytes_freed_attributed");

        let settlement_row = rows_of_target(&rows, SETTLEMENT_TARGET)
            .into_iter()
            .find(|r| r.contains(" epoch=1 "))
            .expect("epoch 1's settlement row must be present");
        let dropped = row_u64(settlement_row, "dropped");
        let bytes_freed = row_u64(settlement_row, "bytes_freed");
        let absent = row_u64(settlement_row, "absent");

        // D3's OWN predicate (R4.3).
        assert_eq!(
            dropped, 0,
            "D3 predicate limb 1 (D_e == 0) must hold; row: {settlement_row}"
        );
        assert_eq!(
            bytes_freed, 0,
            "D3 predicate limb 2 (F_e == 0) must hold; row: {settlement_row}"
        );
        assert!(
            b_att > 0,
            "D3 predicate limb 3 (B_att > 0) must hold; row: {exit_row}"
        );
        assert_eq!(
            absent, 1,
            "the single considered ref must take the Ok(None) absent-key arm: {settlement_row}"
        );
        println!(
            "D3 ABSENT-KEY: REPRODUCED — D_e={dropped} F_e={bytes_freed} B_att={b_att} absent={absent}"
        );
    }

    // ------------------------------------------------------------------
    // `D5` SEQUENTIAL REGIME — the D-T's SOLE UNIVERSE — plus the mechanical
    // per-row Decision-Table evaluation over its recorded rows.
    // ------------------------------------------------------------------

    /// `D5` **SEQUENTIAL REGIME** — the only drive whose rows form a D-T
    /// universe (Step 2). `N = 3000` stamps at `epoch_width = 1` (⇒ 3000
    /// epochs), every key seeded PRESENT with its own tombstone, one tracked
    /// cursor advanced per stamp, one `prune_epoch_tombstones` pass per
    /// stamp.
    ///
    /// **The durable-epoch watermark and the cursor's `delivered` bound are
    /// both `1_000_000`, each set ONCE / re-set idempotently, never the
    /// file's ubiquitous `1000` literal or `track_client`'s hardcoded
    /// `set_delivered(conn, 100)`** (`:204-215`): either literal would clamp
    /// the cursor or the watermark below this drive's `3000` epochs and
    /// silently shrink the D-T's sole universe — the exact hazard the spec's
    /// `D5` paragraphs name. `claimed` is passed as the same `1_000_000`
    /// sentinel on every `confirm_apply_ack`: `advance_on_ack` clamps by
    /// `claimed.min(delivered).min(current_max_epoch)`, and `current_max_\
    /// epoch` already tracks the latest stamped epoch, so the sentinel never
    /// binds — the cursor still advances exactly one epoch per stamp.
    ///
    /// **Closing stamp (deliberate, and NOT one of the N keyed refs).**
    /// `epoch_width = 1` maps `stamp_tombstone`'s `op_seq` directly onto the
    /// epoch number, and ENTRY emission for epoch `e` fires only on the
    /// STAMP that rolls PAST `e` — i.e. on stamp `e + 1`. So after exactly N
    /// keyed stamps, epochs `1 ..= N-1` have entered (and, one pass later
    /// each, drained) but epoch N — the last key's own epoch — is still
    /// OPEN: nothing has stamped past it yet. One additional closing stamp
    /// (a throwaway key, seeding no store entry, never itself drained: its
    /// own epoch stays open at the end) rolls epoch N over so its exit and
    /// settlement rows land inside this capture window too. This is what
    /// makes the capture's `epoch_exit` row count equal the drive's own N
    /// keyed stamps, per R4.6's per-kind gate below — verified here, not
    /// assumed.
    ///
    /// Its OWN predicate (R4.3): **I1, I2, I3 hold on every pass**; **P-KEYS
    /// holds on every considered ref**. A violation is asserted immediately
    /// where it is read (R4.4) — this fn does not "fix the test" on a
    /// failure, it records the violating pass/epoch verbatim in the panic
    /// message. This fn does **not** publish a Decision-Table verdict: it
    /// evaluates and records each row's OWN condition as a value (R4.5),
    /// leaving the naming step to the freeze-gated group that owns it.
    // A single fn deliberately, over the drive's own N=3000 loop plus its
    // closing stamp, the R4.6 capture-shape gate, the I1/I2/I3 + P-KEYS
    // per-pass evaluation and the D-T's per-row evaluation — splitting any
    // of these out would separate an assertion from the capture it reads,
    // which is exactly the shape R4.4/R4.6 need kept together in one place.
    #[allow(clippy::too_many_lines)]
    #[tokio::test]
    async fn d5_sequential_regime_bridge_identities_and_p_keys_hold_over_3000_epochs() {
        const N: u64 = 3000;
        let (_svc, factory, frontier, registry, key_writer) = gated_sync();
        let (conn, client) = register_device(&registry, "dev-d5").await;
        let map = "omap";

        // Set ONCE before the stamp loop, never lowered — exceeds the
        // highest epoch this drive can reach (N + 1) by more than two orders
        // of magnitude.
        frontier.set_durable_epoch_watermark(1_000_000);

        let (guard, sink) = capture_tracing_rows();

        for i in 1..=N {
            let key = format!("d5-k{i}");
            let tag = format!("D5TAG{i}");
            // Every key seeded PRESENT with its own tombstone, before its
            // epoch can possibly roll and drain.
            seed_or_map(&factory, map, &key, &[], &[tag.as_str()]).await;
            frontier.stamp_tombstone(map, &key, &tag);
            // Before EACH confirm_apply_ack, per the drive text.
            frontier.set_delivered(conn, 1_000_000);
            let advanced = frontier.confirm_apply_ack(&client, 1_000_000, conn).await;
            assert!(advanced, "D5: the tracked cursor must advance on stamp {i}");
            // One prune_epoch_tombstones pass per stamp.
            prune_epoch_tombstones(&frontier, &factory, &key_writer).await;
        }

        // The closing stamp: rolls epoch N over so its own exit/settlement
        // rows land inside this capture window (see the doc comment above).
        frontier.stamp_tombstone(map, "d5-closing-key", "D5-CLOSE");
        frontier.set_delivered(conn, 1_000_000);
        let closing_advanced = frontier.confirm_apply_ack(&client, 1_000_000, conn).await;
        assert!(
            closing_advanced,
            "D5: the tracked cursor must advance on the closing stamp"
        );
        prune_epoch_tombstones(&frontier, &factory, &key_writer).await;

        drop(guard);
        let rows = sink.lock().unwrap().clone();

        // R4.6: N draining invocations (all but the very first of the N+1
        // total, which finds nothing yet rolled) produce N epoch_exit rows
        // and N settlement rows (every D5 epoch has exactly one considered
        // ref, so the exit-row/settlement-row asymmetry the Delta names
        // never triggers here); N+1 total invocations produce N+1 pass rows
        // — exactly once per invocation, on every path, per C1's tip-CONFIRMED
        // fact.
        let expected_epoch_exit = usize::try_from(N).expect("N fits in usize");
        let expected_settlement = usize::try_from(N).expect("N fits in usize");
        let expected_prune_pass = usize::try_from(N + 1).expect("N + 1 fits in usize");
        assert_capture_shape(
            &rows,
            expected_epoch_exit,
            expected_settlement,
            expected_prune_pass,
        );

        // Segment (a)'s open question, verified empirically rather than
        // assumed: does `split_into_passes` recover exactly N+1 passes —
        // i.e. does D5's direct-call shape keep the pass-row count 1:1 with
        // this drive's own `prune_epoch_tombstones` invocation count, the
        // way D1–D3 already showed? (G3 separately proved the PUSH path can
        // trigger hidden internal sweeps that break that 1:1 relationship;
        // D5 never routes through `gated_sync()`'s `SyncService` push path,
        // so no such hidden sweep can fire here.)
        let passes = split_into_passes(&rows);
        assert_eq!(
            passes.len(),
            expected_prune_pass,
            "D5: split_into_passes must recover exactly N+1 passes, matching this \
             drive's own N+1 prune_epoch_tombstones invocations 1:1; rows:\n{rows:#?}"
        );

        // Index once, by the `epoch` field's rendered text, for the I3 /
        // P-KEYS / D-T row 2 reads below.
        let exit_rows: Vec<&str> = rows_of_kind(&rows, RESIDENCY_TARGET, "epoch_exit");
        let settlement_rows: Vec<&str> = rows_of_target(&rows, SETTLEMENT_TARGET);
        let mut exit_by_epoch: std::collections::HashMap<&str, &str> =
            std::collections::HashMap::new();
        for row in &exit_rows {
            exit_by_epoch.insert(row_field(row, "epoch"), row);
        }
        let mut settlement_by_epoch: std::collections::HashMap<&str, &str> =
            std::collections::HashMap::new();
        for row in &settlement_rows {
            settlement_by_epoch.insert(row_field(row, "epoch"), row);
        }

        let mut empty_passes = 0u64;
        let mut draining_passes = 0u64;
        let mut i3_checked = 0u64;
        let mut p_keys_checked = 0u64;
        let mut not_applicable_passes = 0u64;

        for pass_rows in &passes {
            let pass_row = pass_rows
                .last()
                .expect("a pass's own rows always end with its pass row");
            assert!(
                is_row(pass_row, RESIDENCY_TARGET, "prune_pass"),
                "D5: a pass's last row must be its own pass row: {pass_row:?}"
            );
            let k_p = row_u64(pass_row, "considered");
            let e_p = row_bool(pass_row, "empty_drain");

            let exit_rows_in_pass: Vec<&str> = pass_rows
                .iter()
                .copied()
                .filter(|l| is_row(l, RESIDENCY_TARGET, "epoch_exit"))
                .collect();

            // Step 1's scoping: NOT-APPLICABLE on a pass where any
            // `restored_*` exit fired. D5 never restores (no D1/D2-shaped
            // step in this drive), so this is expected to hold vacuously
            // over every pass — recorded as a value below, not assumed.
            let any_restored = exit_rows_in_pass
                .iter()
                .any(|r| row_field(r, "exit_kind").starts_with("Restored"));
            if any_restored {
                not_applicable_passes += 1;
                continue;
            }

            let r_obs_sum: u64 = exit_rows_in_pass
                .iter()
                .map(|r| row_u64(r, "removed_refs_observed"))
                .sum();

            // I1: Σ_e R_obs(e) == K_p, both read off this SAME pass.
            assert_eq!(
                r_obs_sum, k_p,
                "D5 I1 violated on a pass: Σ_e R_obs(e) == K_p must hold; pass rows:\n{pass_rows:?}"
            );
            // I2: E_p == (Σ_e R_obs(e) == 0), E_p off the same pass row.
            assert_eq!(
                e_p,
                r_obs_sum == 0,
                "D5 I2 violated on a pass: empty_drain == (Σ_e R_obs(e) == 0) must hold; \
                 pass rows:\n{pass_rows:?}"
            );

            if e_p {
                empty_passes += 1;
            } else {
                draining_passes += 1;
            }

            // I3 + P-KEYS, per drained epoch in this pass.
            for exit_row in &exit_rows_in_pass {
                let epoch = row_field(exit_row, "epoch");
                let b_obs = row_u64(exit_row, "removed_bytes_observed");
                let b_att = row_u64(exit_row, "bytes_freed_attributed");
                // I3: B_obs(e) <= B_att(e) + B_restored(e). D5's
                // B_restored(e) is 0 on every epoch — this drive never
                // restores.
                assert!(
                    b_obs <= b_att,
                    "D5 I3 violated on epoch {epoch}: B_obs <= B_att + B_restored(0) \
                     must hold; row: {exit_row}"
                );
                i3_checked += 1;

                let settlement_row = settlement_by_epoch.get(epoch).unwrap_or_else(|| {
                    panic!("D5: epoch {epoch}'s settlement row must be present")
                });
                let absent = row_u64(settlement_row, "absent");
                // P-KEYS (precondition, recorded as a VALUE, not assumed):
                // the considered ref's key was present in the store at
                // drain time. Every D5 key is seeded before its epoch can
                // possibly roll, so `absent` is expected 0 on every epoch —
                // a nonzero value here REDs the round rather than silently
                // resolving D-T row 2.
                assert_eq!(
                    absent, 0,
                    "P-KEYS violated on epoch {epoch}: the considered ref's key must be \
                     present in the store at drain time; settlement row: {settlement_row}"
                );
                p_keys_checked += 1;
            }
        }

        assert_eq!(
            not_applicable_passes, 0,
            "D5 never restores: no pass should scope out"
        );
        assert_eq!(
            empty_passes, 1,
            "exactly the first pass (i=1) is an empty drain"
        );
        assert_eq!(
            draining_passes, N,
            "the remaining N passes each drain exactly one epoch"
        );
        assert_eq!(i3_checked, N, "I3 must be checked on all N drained epochs");
        assert_eq!(
            p_keys_checked, N,
            "P-KEYS must be checked on all N considered refs"
        );

        // ------------------------------------------------------------
        // Step 2 — the mechanical per-row Decision-Table evaluation over
        // D5, the D-T's sole universe. Each row's OWN condition is
        // evaluated and recorded as a VALUE below. This is evidence, not a
        // verdict: which row (if any) names this round's reading is a
        // later, freeze-gated determination this group does not make.
        // ------------------------------------------------------------

        // Row 1 (V1 REF-LOSS). Universe: every DrainedByPrune exit row
        // recorded by D5. Condition: exists a row with R_obs < R_ent.
        let row1_condition = exit_rows.iter().any(|r| {
            r.contains("exit_kind=DrainedByPrune")
                && row_u64(r, "removed_refs_observed") < row_u64(r, "refs_at_entry")
        });

        // Row 2 (V2 BOOKKEEPING ATTRIBUTION). Universe: every drained epoch
        // recorded by D5, under precondition P-KEYS (verified above, holding
        // on every considered ref). Condition: exists an epoch with
        // R_obs > 0 AND D_e == 0 AND F_e == 0 AND B_att > 0.
        let row2_condition = settlement_rows.iter().any(|settlement_row| {
            let epoch = row_field(settlement_row, "epoch");
            let dropped = row_u64(settlement_row, "dropped");
            let bytes_freed = row_u64(settlement_row, "bytes_freed");
            let Some(exit_row) = exit_by_epoch.get(epoch) else {
                return false;
            };
            let r_obs = row_u64(exit_row, "removed_refs_observed");
            let b_att = row_u64(exit_row, "bytes_freed_attributed");
            r_obs > 0 && dropped == 0 && bytes_freed == 0 && b_att > 0
        });

        // Row 3 (V3 COUNTER-FAMILY MISNAMING). Universe: every prune pass
        // driven by D5 on which no restored_* exit fired. Condition: I1 or
        // I2 is VIOLATED on at least one such pass. Both were asserted true
        // on every in-scope pass above (R4.4: a violation surfaces as the
        // test's own failure message rather than reaching this line), so
        // this flag is `false` whenever execution reaches here at all.
        let row3_condition = false;

        println!(
            "D5 SEQUENTIAL REGIME: REPRODUCED — I1/I2/I3 held on every in-scope pass \
             ({empty_passes} empty, {draining_passes} draining, {not_applicable_passes} \
             not-applicable), P-KEYS held on {p_keys_checked}/{N} considered refs. \
             D-T row conditions (recorded evidence, NOT a verdict): \
             row1(V1 REF-LOSS)={row1_condition} row2(V2 BOOKKEEPING-ATTRIBUTION)={row2_condition} \
             row3(V3 COUNTER-FAMILY-MISNAMING)={row3_condition}."
        );
    }

    // ==================================================================
    // The reclamation boundary under the interleaving fault: a prune sweep and a
    // second device's cursor ACK released together from a barrier. This is the
    // fault surface this file's scaffold can actually drive (see the module doc's
    // `SimCluster` bypass note) — the interleaving dimension, not a `SimNetwork`
    // partition/delay/reorder.
    //
    // The frontier mutex scopes the whole drain and every claim site takes that
    // same mutex first, so each round takes exactly ONE of two orderings: the ACK
    // completes before the sweep takes its ceiling snapshot, or it begins after the
    // sweep has published its executed watermark. There is no inside-the-sweep
    // ordering, so each round reads which branch it took and asserts THAT branch's
    // consequences rather than a disjunction that both branches would satisfy.
    // ==================================================================

    /// The map/key the reclamation arms drive.
    const RECLAIM_MAP: &str = "omap";
    const RECLAIM_KEY: &str = "k1";
    /// How many epoch-stamped tombstones the fixture puts on that one key: `T1`
    /// lands in epoch 1, `T2` in epoch 2, and so on, one per epoch.
    const RECLAIM_TOMBSTONES: Epoch = 5;
    /// The device tracked before the race starts. Its cursor is the ceiling the
    /// sweep takes if it wins the barrier.
    const DEVICE_A_CURSOR: Epoch = 6;
    /// The racing device's cursor for the boundary arm: strictly below
    /// `DEVICE_A_CURSOR`, so a sweep that won the barrier has already reclaimed
    /// epochs this device still needs.
    const DEVICE_B_BELOW: Epoch = 3;
    /// The racing device's cursor for the complementary arm: strictly above the
    /// ceiling the sweep's snapshot would take, so it is admitted on both orderings.
    const DEVICE_B_ABOVE: Epoch = 9;
    /// Server epoch the fixture rolls to, so neither cursor is clamped by the
    /// current max stamped epoch.
    const FIXTURE_HEAD_EPOCH: Epoch = 10;
    /// Durability fence the fixture opens, wide enough that no pass is dark.
    const FIXTURE_DURABLE_WATERMARK: Epoch = 1000;
    /// The series whose per-round delta names which side of the barrier a round
    /// landed on: it moves once, and only once, on a refused claim.
    const SKIP_COUNTER: &str = METRIC_RECLAMATION_CLAIMS_REJECTED_BELOW_EXECUTED_TOTAL;

    /// One round's fixture.
    struct ReclamationArm {
        factory: Arc<RecordStoreFactory>,
        frontier: Arc<TombstoneFrontier>,
        key_writer: Arc<KeyWriterRegistry>,
        client_b: ClientId,
        conn_b: ConnectionId,
    }

    /// Builds one round's fixture: an OR-Map key holding a live record `R2` beside
    /// tombstones `T1..T5` stamped one per epoch, the server epoch rolled clear of
    /// both cursors, the durability fence opened wide so the pass is non-dark, and
    /// device A tracked at `DEVICE_A_CURSOR`. Device B is in a full resync that has to
    /// reach `device_b_cursor` and holds no claim yet — its ACK is what races the sweep.
    ///
    /// The frontier is built INSIDE `recorder`'s binding on purpose: the registry
    /// resolves its metric handles once, at construction, so a frontier built
    /// outside it would increment handles this render never sees and every counter
    /// assertion below would be asserting about nothing.
    async fn reclamation_arm(
        recorder: &PrometheusRecorder,
        device_b_cursor: Epoch,
    ) -> ReclamationArm {
        let (_svc, factory, frontier, conns, key_writer) =
            metrics::with_local_recorder(recorder, gated_sync);
        let (conn_a, client_a) = register_device(&conns, "dev-sweeper").await;
        let (conn_b, client_b) = register_device(&conns, "dev-claimant").await;

        let tags: Vec<String> = (1..=RECLAIM_TOMBSTONES).map(|e| format!("T{e}")).collect();
        let tag_refs: Vec<&str> = tags.iter().map(String::as_str).collect();
        seed_or_map(&factory, RECLAIM_MAP, RECLAIM_KEY, &["R2"], &tag_refs).await;
        // A device the server does not know confirms an epoch below the head only as the
        // end of a full resync that began there.
        let begin_resync_of_b = |stamped: Epoch| {
            if stamped == device_b_cursor {
                frontier.reset_delivered(conn_b);
            }
        };
        for tag in &tags {
            begin_resync_of_b(frontier.stamp_tombstone(RECLAIM_MAP, RECLAIM_KEY, tag));
        }
        // Roll the server epoch clear of every stamped tombstone, so an ACK above
        // device A's cursor is bounded by the registry rather than by the clamp.
        for epoch in RECLAIM_TOMBSTONES + 1..=FIXTURE_HEAD_EPOCH {
            begin_resync_of_b(frontier.stamp_tombstone(
                RECLAIM_MAP,
                "filler",
                &format!("F{epoch}"),
            ));
        }
        frontier.set_durable_epoch_watermark(FIXTURE_DURABLE_WATERMARK);
        track_client(&frontier, &client_a, conn_a, DEVICE_A_CURSOR).await;

        ReclamationArm {
            factory,
            frontier,
            key_writer,
            client_b,
            conn_b,
        }
    }

    /// The margin the fixture's cursor arithmetic is valid under.
    ///
    /// The refusal branch exists only while the margin is narrower than the gap
    /// between the two device cursors; a wider one is a fixture precondition
    /// failure, not a defect in the boundary, so it is surfaced as one.
    fn checked_margin(registry: &ReclamationRegistry) -> Epoch {
        let margin = registry.margin_epochs();
        assert!(
            margin < DEVICE_A_CURSOR - DEVICE_B_BELOW,
            "these arms need a margin narrower than the gap between the two device cursors \
             for the refusal branch to exist at all; got {margin}"
        );
        margin
    }

    /// The tombstones a pass licensed by `ceiling` must leave behind: every stamped
    /// tag at or above the ceiling and nothing below it. Pinning BOTH directions is
    /// what makes the drained-set assertion falsifiable — a pass that reclaimed
    /// nothing at all would satisfy the "nothing above the ceiling" half alone.
    fn surviving_tombstones(ceiling: Epoch) -> Vec<String> {
        (1..=RECLAIM_TOMBSTONES)
            .filter(|epoch| *epoch >= ceiling)
            .map(|epoch| format!("T{epoch}"))
            .collect()
    }

    /// Spawns device B's ACK at `cursor`, blocked on `barrier`.
    fn spawn_ack(
        arm: &ReclamationArm,
        cursor: Epoch,
        barrier: &Arc<std::sync::Barrier>,
    ) -> tokio::task::JoinHandle<bool> {
        let (frontier, barrier, client, conn) = (
            Arc::clone(&arm.frontier),
            Arc::clone(barrier),
            arm.client_b.clone(),
            arm.conn_b,
        );
        tokio::spawn(async move {
            barrier.wait();
            frontier.confirm_apply_ack(&client, cursor, conn).await
        })
    }

    /// Spawns a full prune pass, blocked on `barrier`.
    fn spawn_sweep(
        arm: &ReclamationArm,
        barrier: &Arc<std::sync::Barrier>,
    ) -> tokio::task::JoinHandle<()> {
        let (frontier, factory, writer, barrier) = (
            Arc::clone(&arm.frontier),
            Arc::clone(&arm.factory),
            Arc::clone(&arm.key_writer),
            Arc::clone(barrier),
        );
        tokio::spawn(async move {
            barrier.wait();
            prune_epoch_tombstones(&frontier, &factory, &writer).await;
        })
    }

    /// Releases device B's ACK at `cursor` and a full prune pass from a shared
    /// barrier, and reports whether the ACK advanced a cursor.
    ///
    /// `ack_head_start` applies scheduling pressure and nothing else: it decides
    /// which of the two tasks is spawned LAST, and a `Barrier`'s last arrival
    /// proceeds immediately while the earlier one has to be woken. Without that
    /// alternation a run collapses onto whichever ordering the wake-up cost happens
    /// to favour and leaves the other branch unexercised. Both tasks are still
    /// runnable at the same instant and still contend for the real frontier mutex,
    /// and every round READS the branch it actually took off the skip counter rather
    /// than assuming the nudge worked.
    async fn race_ack_against_sweep(
        arm: &ReclamationArm,
        cursor: Epoch,
        ack_head_start: bool,
    ) -> bool {
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let (ack, sweep) = if ack_head_start {
            let sweep = spawn_sweep(arm, &barrier);
            (spawn_ack(arm, cursor, &barrier), sweep)
        } else {
            let ack = spawn_ack(arm, cursor, &barrier);
            (ack, spawn_sweep(arm, &barrier))
        };
        let (advanced, swept) = tokio::join!(ack, sweep);
        swept.expect("sweep task");
        advanced.expect("ack task")
    }

    /// Reads a rendered counter out of a Prometheus render. An absent series is a
    /// hard error rather than a zero: the registry touches every series at
    /// construction, so an absent one means this render is not observing the
    /// registry under test and every delta read off it would be meaningless.
    fn rendered_counter(rendered: &str, name: &str) -> u64 {
        rendered
            .lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix(' '))
            .unwrap_or_else(|| panic!("series {name} is absent from the render:\n{rendered}"))
            .parse()
            .unwrap_or_else(|e| panic!("series {name} did not render a u64: {e}"))
    }

    /// Asserts the stored value a pass licensed by `ceiling` must leave behind:
    /// exactly the tombstones at or above it, and the live record untouched.
    async fn assert_drained_set(arm: &ReclamationArm, ceiling: Epoch, round: &str) {
        let (live, mut tombstones) = stored_or_map(&arm.factory, RECLAIM_MAP, RECLAIM_KEY).await;
        tombstones.sort();
        assert_eq!(
            tombstones,
            surviving_tombstones(ceiling),
            "{round}: the pass reclaimed exactly the epochs below its ceiling {ceiling}"
        );
        assert_eq!(
            live,
            vec!["R2".to_string()],
            "{round}: the live record is untouched — no resurrection"
        );
    }

    /// One round of the boundary arm: the racing cursor is pinned strictly BELOW
    /// the ceiling the sweep would take from the tracked device alone, and the
    /// round asserts the consequences of the branch it actually took. Reports
    /// whether that round refused the claim.
    async fn boundary_arm_round(
        recorder: &PrometheusRecorder,
        render: &PrometheusHandle,
        round: u64,
    ) -> bool {
        let arm = reclamation_arm(recorder, DEVICE_B_BELOW).await;
        let registry = Arc::clone(arm.frontier.reclamation());
        let margin = checked_margin(&registry);
        let executed_before = registry.executed_watermark(ClaimScope::Global);
        let skipped_before = rendered_counter(&render.render(), SKIP_COUNTER);

        let advanced = race_ack_against_sweep(&arm, DEVICE_B_BELOW, round % 2 == 1).await;

        let executed_after = registry.executed_watermark(ClaimScope::Global);
        let skipped_after = rendered_counter(&render.render(), SKIP_COUNTER);

        // Which ordering this round took, READ rather than guessed: the racing ACK
        // is the only claim in flight, so a single increment of the skip counter IS
        // the refusal branch.
        let refused = skipped_after == skipped_before + 1;
        assert!(
            refused || skipped_after == skipped_before,
            "round {round}: one ACK can be refused at most once, \
             got {skipped_before} -> {skipped_after}"
        );
        assert_eq!(
            advanced, !refused,
            "round {round}: the ACK's own verdict and the skip counter must agree"
        );

        // The executed watermark never walks backwards under churn. The ceiling
        // proposal is deliberately NOT asserted monotone: it legitimately falls when
        // the laggard's claim lands.
        assert!(
            executed_after >= executed_before,
            "round {round}: executed watermark went backwards, \
             {executed_before} -> {executed_after}"
        );

        // The ceiling the pass was actually licensed by: the racing device's cursor
        // when its claim was inside the snapshot, the tracked device's otherwise.
        let ceiling_snapshot = if refused {
            DEVICE_A_CURSOR - margin
        } else {
            DEVICE_B_BELOW - margin
        };
        assert_eq!(
            registry.prune_ceiling(ClaimScope::Global),
            ceiling_snapshot,
            "round {round}: the published ceiling after the race"
        );
        if refused {
            assert!(
                !arm.frontier.is_tracked(&arm.client_b),
                "round {round}: a refused claim records nothing"
            );
            assert!(
                arm.frontier.is_forgotten(&arm.client_b),
                "round {round}: the refused device takes the full-resync path"
            );
        } else {
            assert!(
                arm.frontier.is_tracked(&arm.client_b),
                "round {round}: a claim inside the sweep's snapshot is recorded"
            );
        }

        // Exactly those two orderings and never a third. First half: nothing is left
        // recorded below the watermark the sweep published, measured AFTER the sweep
        // closed. Second half — that no claim was admitted WHILE the sweep held its
        // token — is enforced by the debug assertion at the top of the registry's
        // admission path, which the `ci-sim` profile compiles in: a breaching
        // interleaving aborts this test instead of passing silently.
        assert!(
            registry
                .min_live_claim(ClaimScope::Global)
                .is_none_or(|min| min >= executed_after),
            "round {round}: a claim survives below the executed watermark {executed_after}"
        );

        assert_drained_set(&arm, ceiling_snapshot, &format!("round {round}")).await;
        refused
    }

    /// One round of the complementary arm: the racing cursor is pinned strictly
    /// ABOVE the ceiling the sweep's snapshot would take, so it is admitted on both
    /// orderings. Without this arm the boundary arm alone could not tell a correct
    /// fence from a registry that refuses everything.
    async fn above_boundary_arm_round(
        recorder: &PrometheusRecorder,
        render: &PrometheusHandle,
        round: u64,
    ) {
        let arm = reclamation_arm(recorder, DEVICE_B_ABOVE).await;
        let registry = Arc::clone(arm.frontier.reclamation());
        let margin = checked_margin(&registry);
        let executed_before = registry.executed_watermark(ClaimScope::Global);
        let skipped_before = rendered_counter(&render.render(), SKIP_COUNTER);

        let advanced = race_ack_against_sweep(&arm, DEVICE_B_ABOVE, round % 2 == 1).await;

        let executed_after = registry.executed_watermark(ClaimScope::Global);
        assert_eq!(
            rendered_counter(&render.render(), SKIP_COUNTER),
            skipped_before,
            "round {round}: a claim above the sweep's ceiling is admitted on BOTH orderings"
        );
        assert!(
            advanced,
            "round {round}: the ACK above the ceiling advances a cursor"
        );
        assert!(
            arm.frontier.is_tracked(&arm.client_b),
            "round {round}: the device above the ceiling stays tracked"
        );
        assert!(
            executed_after >= executed_before,
            "round {round}: executed watermark went backwards, \
             {executed_before} -> {executed_after}"
        );

        // The claim sits above the tracked device's cursor, so it never lowers the
        // fleet MIN: the licensed ceiling is the same on both orderings.
        let ceiling_snapshot = DEVICE_A_CURSOR - margin;
        assert_eq!(
            registry.prune_ceiling(ClaimScope::Global),
            ceiling_snapshot,
            "round {round}: a claim above the MIN does not move the ceiling"
        );
        assert_drained_set(&arm, ceiling_snapshot, &format!("round {round}")).await;
    }

    /// The deterministic control: the sweep completes first, THEN the second device
    /// claims strictly below the resulting executed watermark. This is the boundary
    /// arm's refusal branch without the barrier, so a round distribution that
    /// happened to favour one ordering cannot leave the refusal path unexercised.
    async fn deterministic_control_arm(recorder: &PrometheusRecorder, render: &PrometheusHandle) {
        let arm = reclamation_arm(recorder, DEVICE_B_BELOW).await;
        let registry = Arc::clone(arm.frontier.reclamation());
        let margin = checked_margin(&registry);
        prune_epoch_tombstones(&arm.frontier, &arm.factory, &arm.key_writer).await;

        let executed = registry.executed_watermark(ClaimScope::Global);
        assert_eq!(
            executed,
            DEVICE_A_CURSOR - margin,
            "the completed sweep publishes the ceiling it consumed as executed"
        );
        let skipped_before = rendered_counter(&render.render(), SKIP_COUNTER);
        let advanced = arm
            .frontier
            .confirm_apply_ack(&arm.client_b, DEVICE_B_BELOW, arm.conn_b)
            .await;

        assert!(
            !advanced,
            "a claim strictly below the executed watermark is refused"
        );
        assert_eq!(
            rendered_counter(&render.render(), SKIP_COUNTER),
            skipped_before + 1,
            "the refusal is counted exactly once"
        );
        assert!(
            !arm.frontier.is_tracked(&arm.client_b),
            "the refused device records nothing"
        );
        assert!(
            arm.frontier.is_forgotten(&arm.client_b),
            "the refused device takes the full-resync path"
        );
        assert_eq!(
            registry.executed_watermark(ClaimScope::Global),
            executed,
            "a refusal moves no watermark"
        );
        assert_eq!(
            registry.prune_ceiling(ClaimScope::Global),
            DEVICE_A_CURSOR - margin,
            "a refusal leaves the claim set, and therefore the ceiling, as it found it"
        );
        assert_drained_set(&arm, DEVICE_A_CURSOR - margin, "control").await;
    }

    /// A prune sweep raced against a second device's cursor ACK, over three arms.
    ///
    /// The boundary arm pins the racing cursor strictly BELOW the ceiling the sweep
    /// would take from the tracked device alone and asserts branch-split: the claim
    /// is recorded when it reached the registry before the snapshot, and is REFUSED
    /// when the drain won — the refusal is the correct answer there, because the pass
    /// really did reclaim epochs that device still needs, and a resync fence is the
    /// honest reply. The complementary arm pins it strictly ABOVE that ceiling and
    /// asserts admission on both orderings, which is what makes the watermark a
    /// boundary rather than a blanket refusal. The control removes the barrier
    /// entirely so the refusal path is exercised deterministically rather than by
    /// luck of the scheduler.
    #[tokio::test(flavor = "multi_thread")]
    async fn reclamation_boundary_holds_when_a_sweep_races_a_second_devices_ack() {
        let recorder = PrometheusBuilder::new().build_recorder();
        let render = recorder.handle();

        let mut refused_rounds = 0u32;
        for round in 0..64u64 {
            if boundary_arm_round(&recorder, &render, round).await {
                refused_rounds += 1;
            }
        }
        for round in 0..64u64 {
            above_boundary_arm_round(&recorder, &render, round).await;
        }
        deterministic_control_arm(&recorder, &render).await;

        // Decision-neutral: which side of the barrier the raced arm actually landed
        // on, per round, so a run whose distribution collapsed onto one branch is
        // visible in the transcript rather than silently under-exercised. It reads
        // counters the assertions above already consumed; it decides nothing.
        let recorded_rounds = 64 - refused_rounds;
        println!(
            "RECLAMATION RACE | boundary arm 64 rounds: {recorded_rounds} recorded / \
             {refused_rounds} refused | complementary arm: 64/64 admitted | control: refused"
        );
    }

    // ==================================================================
    // The removal-site OBSERVATION line, read at ROW granularity across a spawn,
    // under the same interleaving fault the arms above drive: a prune sweep and a
    // second device's cursor ACK released together from a barrier.
    //
    // The capture binding is thread-local, so the spawned sweep's rows reach this
    // leg's sink only because the sweep's future carries the subscriber with it. A
    // leg that spawned the drain WITHOUT carrying it would read an EMPTY capture
    // and then "pass" on terms it never read, so every round gates on a non-empty
    // capture before touching a field.
    //
    // Each round takes exactly one of the two barrier orderings, reads WHICH one
    // off the skip counter, and asserts that branch's consequences — the licensed
    // ceiling decides which epochs the sweep was allowed to remove, so the two
    // branches predict DIFFERENT removal-line sets and neither satisfies the
    // other's assertion.
    // ==================================================================

    /// The removal line's own `tracing` target. It carries no `kind`
    /// discriminant — its target does that work — so rows are selected by target
    /// alone.
    const REMOVAL_TARGET: &str = "topgun_server::tombstone_frontier::removal";

    /// The line's field set, in rendered order. Read by name on every round, so a
    /// field that stopped rendering REDs here rather than being silently skipped.
    const REMOVAL_FIELDS: [&str; 8] = [
        "ts",
        "op_seq",
        "epoch",
        "refs_returned",
        "refs_at_entry",
        "bytes_returned",
        "watermark",
        "ceiling",
    ];

    /// How many raced rounds the leg drives. Each builds its own fixture, so the
    /// count buys interleavings rather than repetitions of one schedule.
    const ORIGIN_LINE_ROUNDS: u64 = 32;

    /// A tag pushed back into epoch 1's index entry the way a failed storage drop
    /// puts it there — AFTER that epoch's slot was frozen by rollover.
    ///
    /// This is what makes the line's `refs_returned` term falsifiable. On a
    /// fixture where every epoch holds exactly one ref, a `refs_returned` copied
    /// from the entry-side slot and a `refs_returned` read from the removal render
    /// the same digits, so no assertion on it could tell an observation from a
    /// copy. A restore moves the removal's count without moving the slot's, and
    /// the two terms then disagree on one line.
    const RESTORED_TAG: &str = "TX";

    /// Epoch 1's terms after the restore: the removal returns both `T1` and
    /// `RESTORED_TAG`, while the slot still records the one ref that was stamped
    /// before rollover.
    const RESTORED_EPOCH: Epoch = 1;
    const RESTORED_REFS_RETURNED: u64 = 2;
    const RESTORED_REFS_AT_ENTRY: u64 = 1;
    /// Both tags are two bytes wide, so the observed byte total is 4.
    const RESTORED_BYTES_RETURNED: u64 = 4;

    /// One round's fixture: the reclamation arm above, plus `RESTORED_TAG` put
    /// back into epoch 1's index entry and into the stored value, so the store and
    /// the index agree about what is there to drop.
    async fn origin_line_arm(recorder: &PrometheusRecorder) -> ReclamationArm {
        let arm = reclamation_arm(recorder, DEVICE_B_BELOW).await;
        let tags: Vec<String> = (1..=RECLAIM_TOMBSTONES)
            .map(|epoch| format!("T{epoch}"))
            .chain(std::iter::once(RESTORED_TAG.to_string()))
            .collect();
        let tag_refs: Vec<&str> = tags.iter().map(String::as_str).collect();
        seed_or_map(&arm.factory, RECLAIM_MAP, RECLAIM_KEY, &["R2"], &tag_refs).await;
        arm.frontier.restore_tombstone_ref(
            RESTORED_EPOCH,
            TombstoneRef {
                map: RECLAIM_MAP.to_string(),
                key: RECLAIM_KEY.to_string(),
                tag: RESTORED_TAG.to_string(),
            },
        );
        arm
    }

    /// Spawns a full prune pass blocked on `barrier`, with `dispatch` carried INTO
    /// the spawned future so the pass's rows reach the capture that built it.
    /// Same thread model and same runtime flavour as `spawn_sweep`; the wrapper is
    /// the only difference.
    fn spawn_sweep_with_subscriber(
        arm: &ReclamationArm,
        barrier: &Arc<std::sync::Barrier>,
        dispatch: tracing::Dispatch,
    ) -> tokio::task::JoinHandle<()> {
        use tracing::instrument::WithSubscriber as _;
        let (frontier, factory, writer, barrier) = (
            Arc::clone(&arm.frontier),
            Arc::clone(&arm.factory),
            Arc::clone(&arm.key_writer),
            Arc::clone(barrier),
        );
        tokio::spawn(
            async move {
                barrier.wait();
                prune_epoch_tombstones(&frontier, &factory, &writer).await;
            }
            .with_subscriber(dispatch),
        )
    }

    /// Empties the shared sink and returns what was in it, so successive rounds
    /// read their own rows and never a predecessor's.
    fn take_rows(sink: &Arc<std::sync::Mutex<Vec<String>>>) -> Vec<String> {
        std::mem::take(&mut *sink.lock().unwrap())
    }

    /// Removal rows indexed by the epoch each one removed. A duplicate epoch is a
    /// hard error: the site fires once per removed epoch, so two rows for one
    /// epoch would mean the drain removed it twice.
    fn removal_rows_by_epoch(rows: &[String]) -> std::collections::BTreeMap<Epoch, String> {
        let mut by_epoch = std::collections::BTreeMap::new();
        for row in rows_of_target(rows, REMOVAL_TARGET) {
            let epoch = row_u64(row, "epoch");
            assert!(
                by_epoch.insert(epoch, row.to_string()).is_none(),
                "two removal rows for epoch {epoch}: {rows:#?}"
            );
        }
        by_epoch
    }

    /// A removal row stripped of the two terms that legitimately differ between
    /// two drains of the same removal: `ts`, which is wall-clock and is never a
    /// join key, and `ceiling`, which is the licence the round's own barrier
    /// ordering handed the sweep and is asserted separately against that branch.
    /// Everything else — target, message, and every remaining field with its
    /// value — must match the quiescent drain's line verbatim.
    fn removal_signature(row: &str) -> String {
        row.split_whitespace()
            .filter(|token| !token.starts_with("ts=") && !token.starts_with("ceiling="))
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Asserts the frozen field set renders by name, and that the restored epoch's
    /// line reports what the REMOVAL returned rather than what the slot recorded.
    fn assert_removal_line_terms(row: &str, epoch: Epoch, ceiling: Epoch, round: &str) {
        for field in REMOVAL_FIELDS {
            row_field(row, field);
        }
        assert_eq!(
            row_u64(row, "epoch"),
            epoch,
            "{round}: the join key must carry the removed epoch: {row}"
        );
        assert_eq!(
            row_u64(row, "ceiling"),
            ceiling,
            "{round}: the line must carry the licence THIS round's ordering handed \
             the sweep: {row}"
        );
        assert_eq!(
            row_u64(row, "watermark"),
            FIXTURE_DURABLE_WATERMARK,
            "{round}: the line must carry the durability watermark the pass ran under: {row}"
        );
        if epoch != RESTORED_EPOCH {
            return;
        }
        assert_eq!(
            row_u64(row, "refs_returned"),
            RESTORED_REFS_RETURNED,
            "{round}: OBSERVATION ARM — `refs_returned != refs.len()`. Epoch \
             {RESTORED_EPOCH} had one ref when its slot froze and TWO when the index \
             removal ran, so a line reporting the entry-side count here is a second \
             copy of the slot, not an observation of the removal: {row}"
        );
        assert_eq!(
            row_u64(row, "refs_at_entry"),
            RESTORED_REFS_AT_ENTRY,
            "{round}: the entry-side term must still carry what the slot recorded at \
             rollover, so the divergence is visible on ONE line: {row}"
        );
        assert_eq!(
            row_u64(row, "bytes_returned"),
            RESTORED_BYTES_RETURNED,
            "{round}: the observed byte total must cover both removed refs: {row}"
        );
    }

    /// The quiescent reference drain: the same fixture, nothing racing it, driven
    /// inline on the capturing thread. Every raced round compares its own line for
    /// an epoch against the line this produced for that same epoch.
    async fn quiescent_removal_rows(
        recorder: &PrometheusRecorder,
        sink: &Arc<std::sync::Mutex<Vec<String>>>,
    ) -> std::collections::BTreeMap<Epoch, String> {
        let arm = origin_line_arm(recorder).await;
        let registry = Arc::clone(arm.frontier.reclamation());
        let ceiling = DEVICE_A_CURSOR - checked_margin(&registry);
        drop(take_rows(sink));

        prune_epoch_tombstones(&arm.frontier, &arm.factory, &arm.key_writer).await;

        let rows = take_rows(sink);
        assert!(
            !rows.is_empty(),
            "quiescent leg: the capture is EMPTY — nothing below could have been read"
        );
        let by_epoch = removal_rows_by_epoch(&rows);
        assert_eq!(
            by_epoch.keys().copied().collect::<Vec<_>>(),
            (1..ceiling).collect::<Vec<_>>(),
            "quiescent leg: an unraced pass licensed by ceiling {ceiling} removes exactly \
             the epochs below it; capture was:\n{rows:#?}"
        );
        for (epoch, row) in &by_epoch {
            assert_removal_line_terms(row, *epoch, ceiling, "quiescent leg");
        }
        assert_drained_set(&arm, ceiling, "quiescent leg").await;
        by_epoch
    }

    /// One raced round. Reports whether the racing claim was refused — that is,
    /// which of the two barrier orderings this round took.
    async fn origin_line_round(
        recorder: &PrometheusRecorder,
        render: &PrometheusHandle,
        dispatch: &tracing::Dispatch,
        sink: &Arc<std::sync::Mutex<Vec<String>>>,
        quiescent: &std::collections::BTreeMap<Epoch, String>,
        round: u64,
    ) -> bool {
        let arm = origin_line_arm(recorder).await;
        let registry = Arc::clone(arm.frontier.reclamation());
        let margin = checked_margin(&registry);
        let skipped_before = rendered_counter(&render.render(), SKIP_COUNTER);
        drop(take_rows(sink));

        // Same alternation the sibling arms use: which task is spawned LAST decides
        // which side of the barrier proceeds without a wake-up, so both orderings get
        // exercised instead of whichever the scheduler happens to favour.
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let (ack, sweep) = if round % 2 == 1 {
            let sweep = spawn_sweep_with_subscriber(&arm, &barrier, dispatch.clone());
            (spawn_ack(&arm, DEVICE_B_BELOW, &barrier), sweep)
        } else {
            let ack = spawn_ack(&arm, DEVICE_B_BELOW, &barrier);
            (
                ack,
                spawn_sweep_with_subscriber(&arm, &barrier, dispatch.clone()),
            )
        };
        let (advanced, swept) = tokio::join!(ack, sweep);
        swept.expect("sweep task");
        let advanced = advanced.expect("ack task");

        // Which ordering this round took, READ rather than guessed: the racing ACK is
        // the only claim in flight, so a single increment of the skip counter IS the
        // refusal branch.
        let skipped_after = rendered_counter(&render.render(), SKIP_COUNTER);
        let refused = skipped_after == skipped_before + 1;
        assert!(
            refused || skipped_after == skipped_before,
            "round {round}: one ACK can be refused at most once, \
             got {skipped_before} -> {skipped_after}"
        );
        assert_eq!(
            advanced, !refused,
            "round {round}: the ACK's own verdict and the skip counter must agree"
        );
        let ceiling = if refused {
            DEVICE_A_CURSOR - margin
        } else {
            DEVICE_B_BELOW - margin
        };

        // NON-EMPTINESS GATE, before any term is read. An empty capture here means the
        // spawned sweep's rows never reached this sink, which is a RED — not a round
        // that observed no violation.
        let rows = take_rows(sink);
        assert!(
            !rows.is_empty(),
            "round {round}: the capture is EMPTY — the spawned sweep's rows did not reach \
             the sink, so every term below would be read off nothing"
        );
        assert_eq!(
            rows_of_kind(&rows, RESIDENCY_TARGET, "prune_pass").len(),
            1,
            "round {round}: exactly one pass row per driven sweep; capture was:\n{rows:#?}"
        );

        // The branch's own consequence, never a disjunction both branches satisfy: the
        // licensed ceiling decides which epochs were removable at all, so the two
        // orderings predict different removal-line sets.
        let observed = removal_rows_by_epoch(&rows);
        let branch = if refused { "refused" } else { "admitted" };
        assert_eq!(
            observed.keys().copied().collect::<Vec<_>>(),
            (1..ceiling).collect::<Vec<_>>(),
            "round {round} ({branch} branch): a pass licensed by ceiling {ceiling} emits one \
             removal line per epoch below it and none at or above it; capture was:\n{rows:#?}"
        );

        for (epoch, row) in &observed {
            assert_removal_line_terms(row, *epoch, ceiling, &format!("round {round} ({branch})"));
            let reference = quiescent.get(epoch).unwrap_or_else(|| {
                panic!("round {round}: the quiescent leg emitted no line for epoch {epoch}")
            });
            assert_eq!(
                removal_signature(row),
                removal_signature(reference),
                "round {round} ({branch} branch): the raced removal of epoch {epoch} must render \
                 the SAME shape and the SAME field values as the quiescent drain of that same \
                 epoch, `ts` and the round's own `ceiling` apart"
            );
        }

        assert_drained_set(&arm, ceiling, &format!("round {round}")).await;
        refused
    }

    /// The removal-site observation line, proven correct under the interleaving
    /// fault: a prune sweep and a second device's cursor ACK released together
    /// from a barrier, with the sweep spawned onto a worker thread.
    ///
    /// The line is read at ROW granularity across that spawn because the sweep's
    /// future carries the capture subscriber with it. Each round reads which of
    /// the two barrier orderings it took off the skip counter and asserts THAT
    /// branch's removal-line set, and every line is compared against the quiescent
    /// drain's line for the same epoch, so a raced removal that rendered a
    /// different shape or a different value would fail rather than be absorbed
    /// into a disjunction.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_removal_line_holds_its_shape_when_a_sweep_races_a_second_devices_ack() {
        let recorder = PrometheusBuilder::new().build_recorder();
        let render = recorder.handle();
        // One capture for the whole leg: installing and dropping a subscriber
        // rebuilds the process-wide callsite-interest cache, so doing it per round
        // would widen a window in which this leg's own callsites read as
        // uninteresting and rows go missing.
        let (_capture, dispatch, sink) = capture_tracing_rows_with_dispatch();

        let quiescent = quiescent_removal_rows(&recorder, &sink).await;

        let mut refused_rounds = 0u32;
        for round in 0..ORIGIN_LINE_ROUNDS {
            if origin_line_round(&recorder, &render, &dispatch, &sink, &quiescent, round).await {
                refused_rounds += 1;
            }
        }

        // Decision-neutral: which side of the barrier each round landed on, so a run
        // whose distribution collapsed onto one ordering is visible in the transcript
        // rather than silently under-exercised. It decides nothing.
        let admitted_rounds =
            u32::try_from(ORIGIN_LINE_ROUNDS).unwrap_or(u32::MAX) - refused_rounds;
        println!(
            "REMOVAL LINE UNDER INTERLEAVING | {ORIGIN_LINE_ROUNDS} raced rounds: \
             {refused_rounds} refused / {admitted_rounds} admitted | quiescent reference: \
             {} epoch(s) | rows read across the spawn via with_subscriber",
            quiescent.len()
        );
    }

    // ==================================================================
    // A walk that skips a subtree must not confirm an epoch stamped in it.
    // ==================================================================

    /// A walk that descends to one key and skips another confirms no epoch
    /// whose tombstone sits under the key it skipped (TG-MRK-002).
    ///
    /// Fault scenario: a writer interleaved with the walk (an `OR_REMOVE` on
    /// the skipped key, landing after the round's root), then the client's
    /// connection dropping before the walk reaches that key. The client has
    /// by then acknowledged whatever the one leaf it received conveyed. If
    /// that leaf conveyed the live epoch, the acknowledgement moves the
    /// client's cursor past the remove it never saw, the prune drops the
    /// tombstone, and the client's stale live record can come back.
    ///
    /// The scaffold is nested here because the module's `gated_sync` builds
    /// its record stores without observers, which leaves the in-memory Merkle
    /// trees empty, and `track_client` forces `delivered` to a fixed value,
    /// which would mask the value under test. This one pairs every record
    /// store with a per-partition `MerkleMutationObserver` over the manager
    /// the `SyncService` reads — the pairing a `SimNode` sets up through
    /// `MerkleObserverFactory` and `with_observer_factories` in
    /// `sim/cluster.rs` — so the fallback trees follow the stores.
    ///
    /// Why a tombstone is in the trees no later than its epoch is readable:
    /// `OR_REMOVE` awaits `update_in_place` before it stamps, and
    /// `DefaultRecordStore::update_in_place` fires the record-store observers
    /// (`notify_in_place_write`) under the cell lock before it returns. The
    /// nested `or_remove` keeps that order. A slot never holds one live tag
    /// twice (an op-path add goes through `apply_or_delta`, which replaces an
    /// entry of its tag; the push merge skips an inbound record whose tag is
    /// stored), so a leaf hash over the tag set reflects the slot.
    ///
    /// The last step is the control: the same device on a fresh connection
    /// starts a new round after the remove, legitimately confirms the newer
    /// epoch, and the prune then does drop the tombstone — so "still stored"
    /// above is not a prune that never runs.
    #[tokio::test(flavor = "multi_thread")]
    #[allow(clippy::too_many_lines)] // one scenario read top to bottom: seed, round, fault, prune, control
    #[allow(clippy::items_after_statements)] // the scaffold sits under the imports it needs
    async fn partial_walk_never_confirms_a_tombstone_in_a_skipped_subtree() {
        use crate::storage::factory::ObserverFactory;
        use crate::storage::merkle_sync::MerkleMutationObserver;
        use crate::storage::mutation_observer::MutationObserver;
        use crate::storage::MutateOutcome;
        use topgun_core::messages::{
            ORMapMerkleReqBucket, ORMapMerkleReqBucketPayload, ORMapSyncRespRootPayload,
        };

        const MAP: &str = "omap";
        const K: &str = "walk-k";
        const K_TAG: &str = "k-tag";

        /// One Merkle observer per `(map, partition)` record store.
        struct PartitionMerkleObservers(Arc<MerkleSyncManager>);

        impl ObserverFactory for PartitionMerkleObservers {
            fn create_observer(
                &self,
                map_name: &str,
                partition_id: u32,
            ) -> Option<Arc<dyn MutationObserver>> {
                Some(Arc::new(MerkleMutationObserver::new(
                    Arc::clone(&self.0),
                    map_name.to_string(),
                    partition_id,
                )))
            }
        }

        /// The trie path of a key's leaf: the first three hex digits of its hash.
        fn leaf_path(key: &str) -> String {
            format!("{:08x}", topgun_core::hash::fnv1a_hash(key))[..3].to_string()
        }

        /// Removes `tag` from `key` in the op path's order: the store write
        /// under the key's writer, then the epoch stamp.
        async fn or_remove(
            factory: &RecordStoreFactory,
            frontier: &TombstoneFrontier,
            key_writer: &KeyWriterRegistry,
            key: &str,
            tag: &str,
        ) -> Epoch {
            let _guard = key_writer.acquire(MAP, key).await;
            let mut apply = |value: &mut RecordValue| {
                if let RecordValue::OrMap {
                    records,
                    tombstones,
                } = value
                {
                    records.retain(|record| record.tag != tag);
                    tombstones.push(tag.to_string());
                }
                MutateOutcome {
                    changed: true,
                    witness: None,
                }
            };
            let written = factory
                .get_or_create(MAP, hash_to_partition(key))
                .update_in_place(
                    &KeyWriteToken::for_test(MAP, key),
                    key,
                    None,
                    CallerProvenance::CrdtMerge,
                    &mut apply,
                )
                .await
                .expect("remove write");
            assert!(written, "fixture: {key} is seeded before it is removed");
            frontier.stamp_tombstone(MAP, key, tag)
        }

        async fn sync_init(
            svc: &Arc<SyncService>,
            conn: ConnectionId,
            claimed_epoch: Epoch,
        ) -> ORMapSyncRespRootPayload {
            match Arc::clone(svc)
                .oneshot(Operation::ORMapSyncInit {
                    ctx: make_ctx_conn(conn),
                    payload: ORMapSyncInit {
                        map_name: MAP.to_string(),
                        root_hash: 0,
                        bucket_hashes: std::collections::HashMap::new(),
                        last_sync_timestamp: None,
                        claimed_epoch: Some(claimed_epoch),
                    },
                })
                .await
                .expect("ORMapSyncInit")
            {
                OperationResponse::Message(message) => match *message {
                    Message::ORMapSyncRespRoot(root) => root.payload,
                    other => panic!("expected ORMapSyncRespRoot, got {other:?}"),
                },
                other => panic!("expected a message, got {other:?}"),
            }
        }

        async fn request_bucket(svc: &Arc<SyncService>, conn: ConnectionId, path: &str) -> Message {
            match Arc::clone(svc)
                .oneshot(Operation::ORMapMerkleReqBucket {
                    ctx: make_ctx_conn(conn),
                    payload: ORMapMerkleReqBucket {
                        payload: ORMapMerkleReqBucketPayload {
                            map_name: MAP.to_string(),
                            path: path.to_string(),
                        },
                    },
                })
                .await
                .expect("ORMapMerkleReqBucket")
            {
                OperationResponse::Message(message) => *message,
                other => panic!("expected a message for path {path:?}, got {other:?}"),
            }
        }

        // The fallback read source: a null data store, no durable index, and
        // the trees kept by the observers.
        let manager = Arc::new(MerkleSyncManager::default());
        let factory = Arc::new(
            RecordStoreFactory::new(
                StorageConfig::default(),
                Arc::new(NullDataStore),
                Vec::new(),
            )
            .with_observer_factories(vec![Arc::new(PartitionMerkleObservers(
                Arc::clone(&manager),
            )) as Arc<dyn ObserverFactory>]),
        );
        let frontier = Arc::new(TombstoneFrontier::new(None));
        frontier.set_epoch_width(1); // one epoch per stamp
        let key_writer = Arc::new(KeyWriterRegistry::new());
        let registry = Arc::new(ConnectionRegistry::new());
        let svc = Arc::new(
            SyncService::new(
                manager,
                Arc::clone(&factory),
                Arc::clone(&registry),
                Arc::new(crate::service::domain::query::QueryRegistry::new()),
            )
            .with_frontier(Arc::clone(&frontier), Arc::clone(&key_writer)),
        );

        // ---- 1. K and J under different depth-1 buckets; an epoch is stamped.
        let j = (0..1_000)
            .map(|i| format!("walk-j-{i}"))
            .find(|key| leaf_path(key)[..1] != leaf_path(K)[..1])
            .expect("some key hashes outside one of sixteen buckets");
        seed_or_map(&factory, MAP, K, &[K_TAG], &[]).await;
        seed_or_map(&factory, MAP, &j, &["j-tag"], &[]).await;
        seed_or_map(&factory, MAP, "walk-seed", &["seed-tag"], &[]).await;
        seed_or_map(&factory, MAP, "walk-other", &["other-tag"], &[]).await;
        or_remove(&factory, &frontier, &key_writer, "walk-seed", "seed-tag").await;
        let e0 = frontier.current_epoch();
        assert!(e0 >= 1, "fixture: an epoch is stamped before the round");

        // ---- 2. C is tracked at c0 = e0 on an earlier connection, then the
        // gate goes live; its init is neither regressed nor gated.
        let (conn, client) = register_device(&registry, "dev-partial-walk").await;
        let earlier = ConnectionId(999_999);
        frontier.set_delivered(earlier, e0);
        assert!(frontier.confirm_apply_ack(&client, e0, earlier).await);
        assert_eq!(frontier.cursor(&client), Some(e0), "fixture: c0 = e0");
        frontier.set_durable_epoch_watermark(1000); // protection active
        assert!(!frontier.is_forgotten(&client));

        let root = sync_init(&svc, conn, e0).await;
        assert!(!root.full_resync, "fixture: C is not gated");
        assert_ne!(root.root_hash, 0, "fixture: the trees hold the seeded keys");
        assert_eq!(root.covering_epoch, Some(e0), "the round is fixed at e0");

        // ---- 3. The root path: a client would compare K's bucket, find it
        // equal to its own and skip it.
        match request_bucket(&svc, conn, "").await {
            Message::ORMapSyncRespBuckets(buckets) => assert!(
                buckets.payload.buckets.contains_key(&leaf_path(K)[..1])
                    && buckets.payload.buckets.contains_key(&leaf_path(&j)[..1]),
                "fixture: K and J each have a depth-1 bucket"
            ),
            other => panic!("expected buckets at the root path, got {other:?}"),
        }

        // ---- 4. Fault: a writer removes K's tag after the round's root; a
        // second stamp lets an acknowledgement move strictly past the first.
        let e1 = or_remove(&factory, &frontier, &key_writer, K, K_TAG).await;
        let e2 = or_remove(&factory, &frontier, &key_writer, "walk-other", "other-tag").await;
        assert_eq!((e1, e2), (e0 + 1, e0 + 2), "fixture: one epoch per remove");

        // ---- 5. J's leaf, the only leaf this walk asks for.
        let (conveyed, lists_j) = match request_bucket(&svc, conn, &leaf_path(&j)).await {
            Message::ORMapSyncRespLeaf(leaf) => (
                leaf.payload.covering_epoch,
                leaf.payload.entries.iter().any(|entry| entry.key == j),
            ),
            other => panic!("expected J's leaf, got {other:?}"),
        };
        assert!(lists_j, "fixture: J's leaf lists J");
        assert_eq!(
            conveyed,
            Some(e0),
            "J's leaf conveys the epoch the round was fixed at"
        );
        assert_eq!(
            frontier.delivered(conn),
            e0,
            "J's leaf leaves delivered at the round epoch"
        );

        // ---- 6. Fault: C acknowledges what the leaf conveyed, as a client
        // does on a leaf, and its connection drops before the walk reaches K.
        if let Some(epoch) = conveyed {
            frontier.confirm_apply_ack(&client, epoch, conn).await;
        }
        frontier.remove_connection(conn);

        // ---- 7. One prune pass: C never received K's tombstone, so it stays.
        prune_epoch_tombstones(&frontier, &factory, &key_writer).await;
        assert!(
            stored_or_map(&factory, MAP, K)
                .await
                .1
                .contains(&K_TAG.to_string()),
            "K's tombstone is still stored: no acknowledgement of this walk covers it"
        );

        // ---- 8. Control: a new round on a fresh connection starts after the
        // remove, so it may convey e2; acknowledging that makes e1 eligible.
        let (conn2, client2) = register_device(&registry, "dev-partial-walk").await;
        assert_eq!(client2, client, "fixture: the same device reconnects");
        let root2 = sync_init(&svc, conn2, e0).await;
        assert!(!root2.full_resync, "fixture: C is still not gated");
        assert_eq!(
            root2.covering_epoch,
            Some(e2),
            "a round started after the removes conveys their epoch"
        );
        assert!(frontier.confirm_apply_ack(&client, e2, conn2).await);
        prune_epoch_tombstones(&frontier, &factory, &key_writer).await;
        assert!(
            !stored_or_map(&factory, MAP, K)
                .await
                .1
                .contains(&K_TAG.to_string()),
            "once C has confirmed e2 the prune drops K's tombstone"
        );
    }

    // ==================================================================
    // Op-path replays of a removed add (TG-OR-009). A client OR add keeps
    // its tag, so a replay presents the tag a remove tombstoned. Every op
    // below arrives over a device's client connection, the minting branch,
    // never through the trusted context the sim's own OR writes use.
    // ==================================================================

    mod op_path_replay {
        use super::*;

        use crate::network::connection::OutboundMessage;
        use crate::query::delta_buffer::DeltaBuffer;
        use crate::query::window::LiveWindow;
        use crate::service::domain::crdt::CrdtService;
        use crate::service::domain::journal::JournalStore;
        use crate::service::domain::query::{QueryRegistry, QuerySubscription};
        use crate::service::domain::schema::SchemaService;
        use crate::service::security::{SecurityConfig, WriteAdmission};
        use topgun_core::messages::base::{ClientOp, Query};
        use topgun_core::messages::{ClientOpMessage, ServerEventType};
        use topgun_core::{SystemClock, HLC};

        const MAP: &str = "omap";
        const KEY: &str = "k1";
        /// The add's tag, as the device's own clock made it.
        const TAG: &str = "1700000000000:0:device";

        /// The `SyncService` rig of this file, plus a `CrdtService` over the
        /// same records, frontier and key writers, a journal, and a listener
        /// subscribed to `MAP` on a connection of its own.
        struct Rig {
            crdt: Arc<CrdtService>,
            sync: Arc<SyncService>,
            factory: Arc<RecordStoreFactory>,
            frontier: Arc<TombstoneFrontier>,
            registry: Arc<ConnectionRegistry>,
            key_writer: Arc<KeyWriterRegistry>,
            query_registry: Arc<QueryRegistry>,
            journal: Arc<JournalStore>,
            listener: tokio::sync::mpsc::Receiver<OutboundMessage>,
        }

        fn rig() -> Rig {
            let (sync, factory, frontier, registry, key_writer) = gated_sync();
            let query_registry = Arc::new(QueryRegistry::new());
            let journal = Arc::new(JournalStore::new(1_000));
            let validator = Arc::new(WriteAdmission::new(
                Arc::new(SecurityConfig::default()),
                Arc::new(parking_lot::Mutex::new(HLC::new(
                    "server".to_string(),
                    Box::new(SystemClock),
                ))),
            ));
            let crdt = Arc::new(
                CrdtService::new(
                    Arc::clone(&factory),
                    Arc::clone(&registry),
                    validator,
                    Arc::clone(&query_registry),
                    Arc::new(SchemaService::new()),
                )
                .with_frontier(Arc::clone(&frontier))
                .with_key_writer(Arc::clone(&key_writer))
                .with_journal(Arc::clone(&journal)),
            );
            let (listener_handle, listener) =
                registry.register(ConnectionKind::Client, &ConnectionConfig::default());
            query_registry.register(QuerySubscription {
                query_id: "q-listener".to_string(),
                connection_id: listener_handle.id,
                map_name: MAP.to_string(),
                query: Query {
                    predicate: None,
                    r#where: None,
                    sort: None,
                    limit: None,
                    cursor: None,
                    group_by: None,
                    aggregations: None,
                },
                live_window: Arc::new(LiveWindow::new(vec![], None)),
                fields: None,
                delta_buffer: Arc::new(DeltaBuffer::new(64)),
            });
            Rig {
                crdt,
                sync,
                factory,
                frontier,
                registry,
                key_writer,
                query_registry,
                journal,
                listener,
            }
        }

        fn client_op(
            or_record: Option<WireOrRecord<rmpv::Value>>,
            or_tag: Option<&str>,
        ) -> ClientOp {
            ClientOp {
                id: Some("op".to_string()),
                map_name: MAP.to_string(),
                key: KEY.to_string(),
                or_record: or_record.map(Some),
                or_tag: or_tag.map(|tag| Some(tag.to_string())),
                ..Default::default()
            }
        }

        impl Rig {
            /// Sends `op` as a `CLIENT_OP` over the device connection `conn`.
            async fn send(&self, conn: ConnectionId, op: ClientOp) {
                let mut ctx = OperationContext::new(1, service_names::CRDT, make_timestamp(), 5000);
                ctx.connection_id = Some(conn);
                ctx.partition_id = Some(hash_to_partition(KEY));
                Arc::clone(&self.crdt)
                    .oneshot(Operation::ClientOp {
                        ctx,
                        payload: ClientOpMessage { payload: op },
                    })
                    .await
                    .expect("the op is acknowledged");
            }

            /// The device's add of `TAG`, the same op on every delivery.
            async fn add(&self, conn: ConnectionId) {
                self.send(conn, client_op(Some(wire_record(TAG)), None))
                    .await;
            }

            async fn remove(&self, conn: ConnectionId) {
                self.send(conn, client_op(None, Some(TAG))).await;
            }

            /// Removes `TAG` at epoch 1, then moves the frontier to epoch 2 with
            /// a tombstone of another key, so a claim at 2 confirms epoch 1.
            async fn add_then_remove(&self, conn: ConnectionId) {
                self.add(conn).await;
                self.remove(conn).await;
                self.frontier.stamp_tombstone(MAP, "other", "T2");
                assert_eq!(self.frontier.current_epoch(), 2, "fixture: two epochs");
            }

            /// `(OR_ADD events the listener received since the last call,
            /// journal rows of KEY)`.
            async fn emitted(&mut self) -> (usize, usize) {
                self.query_registry.fence_lanes().await;
                let mut events = 0;
                while let Ok(msg) = self.listener.try_recv() {
                    if let Some(bytes) = msg.payload() {
                        if let Ok(Message::ServerEvent { payload }) =
                            rmp_serde::from_slice::<Message>(bytes)
                        {
                            if payload.event_type == ServerEventType::OR_ADD && payload.key == KEY {
                                events += 1;
                            }
                        }
                    }
                }
                let rows = self
                    .journal
                    .read(0, 1_000, Some(MAP), None)
                    .0
                    .into_iter()
                    .filter(|event| event.key == KEY)
                    .count();
                (events, rows)
            }

            async fn prune(&self) {
                prune_epoch_tombstones(&self.frontier, &self.factory, &self.key_writer).await;
            }
        }

        /// A tracked device whose claim pins the remove's epoch replays its add:
        /// the tombstone is still there, so the replay is suppressed.
        #[tokio::test]
        async fn op_path_replay_from_a_tracked_lagging_device_is_suppressed() {
            let mut rig = rig();
            let (conn, client) = register_device(&rig.registry, "dev-lagging").await;
            rig.add_then_remove(conn).await;
            track_client(&rig.frontier, &client, conn, 1).await;
            rig.frontier.set_durable_epoch_watermark(1000);
            rig.prune().await;
            assert_eq!(
                stored_or_map(&rig.factory, MAP, KEY).await,
                (Vec::new(), vec![TAG.to_string()]),
                "fixture: the lagging claim pins epoch 1, so the tombstone is kept"
            );
            rig.emitted().await;

            rig.add(conn).await;
            assert_eq!(
                (
                    stored_or_map(&rig.factory, MAP, KEY).await,
                    rig.emitted().await.0
                ),
                ((Vec::new(), vec![TAG.to_string()]), 0),
                "(slot, OR_ADD events): the replay is suppressed and the tombstone kept"
            );
        }

        /// The transient residue: a device with a live claim confirms the
        /// remove's epoch while its add is still pending; the prune drops the
        /// tombstone, and the resent add is applied under its tag, fanned out
        /// and journaled. The device's next walk pushes the tag back as the
        /// key's tombstone, which removes it.
        #[tokio::test]
        async fn op_path_replay_after_prune_from_a_confirmed_device_is_applied_then_healed_by_its_push(
        ) {
            let mut rig = rig();
            let (conn, client) = register_device(&rig.registry, "dev-confirmed").await;
            rig.add_then_remove(conn).await;
            track_client(&rig.frontier, &client, conn, 2).await;
            rig.frontier.set_durable_epoch_watermark(1000);
            assert!(
                rig.frontier.is_epoch_prune_eligible(1),
                "fixture: epoch 1 is confirmed"
            );
            rig.prune().await;
            assert!(
                stored_or_map(&rig.factory, MAP, KEY).await.1.is_empty(),
                "fixture: the prune drops the tombstone"
            );
            let (_, rows_before) = rig.emitted().await;

            rig.add(conn).await;
            let (events, rows) = rig.emitted().await;
            assert_eq!(
                (
                    stored_or_map(&rig.factory, MAP, KEY).await,
                    events,
                    rows - rows_before
                ),
                ((vec![TAG.to_string()], Vec::new()), 1, 1),
                "(slot, OR_ADD events, journal rows): the replay is applied under the device's \
                 tag, fanned out once and journaled once"
            );

            Arc::clone(&rig.sync)
                .oneshot(push_entry(make_ctx_conn(conn), MAP, KEY, &[], &[TAG]))
                .await
                .expect("the push is admitted");
            assert_eq!(
                stored_or_map(&rig.factory, MAP, KEY).await,
                (Vec::new(), vec![TAG.to_string()]),
                "the device's push of its tombstone removes the replayed entry"
            );
        }

        /// The documented residue: a connection whose device identity the server
        /// does not know, so nothing waits for it, replays its add after the
        /// tombstone was pruned, and the add is applied under its tag.
        #[tokio::test]
        async fn op_path_replay_after_prune_from_an_untracked_device_is_applied() {
            let mut rig = rig();
            let (handle, _rx) = rig
                .registry
                .register(ConnectionKind::Client, &ConnectionConfig::default());
            let untracked = handle.id;
            let (tracked, client) = register_device(&rig.registry, "dev-tracked").await;
            rig.add_then_remove(untracked).await;
            track_client(&rig.frontier, &client, tracked, 2).await;
            rig.frontier.set_durable_epoch_watermark(1000);
            rig.prune().await;
            assert!(
                stored_or_map(&rig.factory, MAP, KEY).await.1.is_empty(),
                "fixture: the prune drops the tombstone"
            );
            rig.emitted().await;

            rig.add(untracked).await;
            assert_eq!(
                (
                    stored_or_map(&rig.factory, MAP, KEY).await,
                    rig.emitted().await.0
                ),
                ((vec![TAG.to_string()], Vec::new()), 1),
                "(slot, OR_ADD events): the untracked device's replay is applied under its tag"
            );
        }
    }

    // ==================================================================
    // The prune boundary (TG-OR-010): what a prune took stays refused, and
    // a refused device comes back through one full resync.
    // ==================================================================

    mod prune_boundary {
        use super::*;

        use std::collections::{BTreeMap, BTreeSet};

        use crate::service::domain::crdt::CrdtService;
        use crate::service::domain::schema::SchemaService;
        use crate::service::security::{SecurityConfig, WriteAdmission};
        use crate::storage::datastores::kv_engine::MemKvEngine;
        use crate::storage::datastores::EngineMapDataStore;
        use crate::storage::durable_merkle::DurableMerkle;
        use crate::storage::map_data_store::MapDataStore;
        use crate::tombstone_frontier_impl::prune_boundary_tests::ProbeEngine;
        use crate::tombstone_frontier_impl::{CURSOR_MAP, DEFAULT_FORGET_LAG_EPOCHS};
        use topgun_core::messages::base::{ClientOp, OpOrigin};
        use topgun_core::messages::{
            ClientOpMessage, ORMapMerkleReqBucket, ORMapMerkleReqBucketPayload,
            ORMapSyncRespRootPayload, ServerEventType,
        };
        use topgun_core::types::PrincipalKind;
        use topgun_core::{Principal, SystemClock, HLC};

        const MAP: &str = "omap";
        const KEY: &str = "k1";

        /// A client's add of `tag` to `key`, under one origin.
        fn or_add(id: &str, key: &str, tag: &str) -> ClientOp {
            ClientOp {
                id: Some(id.to_string()),
                map_name: MAP.to_string(),
                key: key.to_string(),
                or_record: Some(Some(wire_record(tag))),
                op_origin: Some(OpOrigin::from_hex(&"0a".repeat(16)).expect("an origin")),
                ..Default::default()
            }
        }

        /// A key's live tags and tombstones.
        type Slot = (BTreeSet<String>, BTreeSet<String>);

        fn tags(of: &[&str]) -> BTreeSet<String> {
            of.iter().map(|tag| (*tag).to_string()).collect()
        }

        /// One server process: records in `store`, sync answered from the
        /// durable index over it, as the server runs.
        struct Node {
            sync: Arc<SyncService>,
            factory: Arc<RecordStoreFactory>,
            frontier: Arc<TombstoneFrontier>,
            registry: Arc<ConnectionRegistry>,
            key_writer: Arc<KeyWriterRegistry>,
        }

        impl Node {
            /// `frontier_store` is `None` where a test sets the durability
            /// watermark by hand, to choose when protection begins.
            fn new(
                store: &Arc<dyn MapDataStore>,
                frontier_store: Option<Arc<dyn MapDataStore>>,
            ) -> Self {
                let factory = Arc::new(RecordStoreFactory::new(
                    StorageConfig::default(),
                    Arc::clone(store),
                    Vec::new(),
                ));
                let frontier = Arc::new(TombstoneFrontier::new(frontier_store));
                frontier.set_epoch_width(1); // one epoch per stamp
                let key_writer = Arc::new(KeyWriterRegistry::new());
                let registry = Arc::new(ConnectionRegistry::new());
                let sync = Arc::new(
                    SyncService::new(
                        Arc::new(MerkleSyncManager::default()),
                        Arc::clone(&factory),
                        Arc::clone(&registry),
                        Arc::new(crate::service::domain::query::QueryRegistry::new()),
                    )
                    .with_frontier(Arc::clone(&frontier), Arc::clone(&key_writer))
                    .with_durable_index(Arc::new(DurableMerkle), Arc::clone(store)),
                );
                Self {
                    sync,
                    factory,
                    frontier,
                    registry,
                    key_writer,
                }
            }

            /// A node over a fresh in-memory engine whose durability watermark
            /// the test sets.
            fn fresh() -> Self {
                let engine = EngineMapDataStore::open(Arc::new(MemKvEngine::new()));
                Self::new(
                    &(Arc::new(engine.expect("a fresh store")) as Arc<dyn MapDataStore>),
                    None,
                )
            }

            /// A started server over `engine`: the frontier keeps its cursors and
            /// the boundary there, and has read them back.
            async fn start(engine: &Arc<ProbeEngine<MemKvEngine>>) -> Self {
                Self::start_with(engine, DEFAULT_FORGET_LAG_EPOCHS).await
            }

            /// A start with a lag limit of `lag` epochs.
            async fn start_with(engine: &Arc<ProbeEngine<MemKvEngine>>, lag: u64) -> Self {
                let store = EngineMapDataStore::open(Arc::clone(engine)).expect("open");
                let store: Arc<dyn MapDataStore> = Arc::new(store);
                let node = Self::new(&store, Some(Arc::clone(&store)));
                node.frontier.set_forget_lag_epochs(lag);
                node.frontier
                    .rebuild_from_durable_store()
                    .await
                    .expect("rebuild");
                node
            }

            /// A new connection of `device`, its cursor read back as the
            /// websocket handler does before any message.
            async fn connect(&self, device: &str) -> (ConnectionId, ClientId) {
                let (conn, client) = register_device(&self.registry, device).await;
                self.frontier.rehydrate(&client).await;
                (conn, client)
            }

            async fn init(
                &self,
                conn: ConnectionId,
                map: &str,
                claimed: Epoch,
            ) -> ORMapSyncRespRootPayload {
                let response = Arc::clone(&self.sync)
                    .oneshot(Operation::ORMapSyncInit {
                        ctx: make_ctx_conn(conn),
                        payload: ORMapSyncInit {
                            map_name: map.to_string(),
                            root_hash: 0,
                            bucket_hashes: std::collections::HashMap::new(),
                            last_sync_timestamp: None,
                            claimed_epoch: Some(claimed),
                        },
                    })
                    .await
                    .expect("ORMapSyncInit");
                match response {
                    OperationResponse::Message(message) => match *message {
                        Message::ORMapSyncRespRoot(root) => root.payload,
                        other => panic!("expected ORMapSyncRespRoot, got {other:?}"),
                    },
                    other => panic!("expected a message, got {other:?}"),
                }
            }

            /// The whole walk below a root: every key the server lists.
            async fn walk(&self, conn: ConnectionId, map: &str) -> BTreeMap<String, Slot> {
                let mut slots = BTreeMap::new();
                let mut paths = vec![String::new()];
                while let Some(path) = paths.pop() {
                    let response = Arc::clone(&self.sync)
                        .oneshot(Operation::ORMapMerkleReqBucket {
                            ctx: make_ctx_conn(conn),
                            payload: ORMapMerkleReqBucket {
                                payload: ORMapMerkleReqBucketPayload {
                                    map_name: map.to_string(),
                                    path: path.clone(),
                                },
                            },
                        })
                        .await
                        .expect("ORMapMerkleReqBucket");
                    let OperationResponse::Message(message) = response else {
                        continue; // an empty tree answers its root path with nothing
                    };
                    match *message {
                        Message::ORMapSyncRespBuckets(buckets) => {
                            paths.extend(
                                buckets
                                    .payload
                                    .buckets
                                    .keys()
                                    .map(|child| format!("{path}{child}")),
                            );
                        }
                        Message::ORMapSyncRespLeaf(leaf) => {
                            slots.extend(leaf.payload.entries.into_iter().map(|entry| {
                                (
                                    entry.key,
                                    (
                                        entry.records.into_iter().map(|r| r.tag).collect(),
                                        entry.tombstones.into_iter().collect(),
                                    ),
                                )
                            }));
                        }
                        other => panic!("expected buckets or a leaf, got {other:?}"),
                    }
                }
                slots
            }

            async fn ack(&self, client: &ClientId, epoch: Epoch, conn: ConnectionId) {
                self.frontier.confirm_apply_ack(client, epoch, conn).await;
            }

            /// A whole connection of `device` as a client runs it: init, walk,
            /// ACK of the conveyed epoch. Returns the connection, whether it was a
            /// full resync, and the slots it walked.
            async fn sync(
                &self,
                device: &str,
                claimed: Epoch,
            ) -> (ConnectionId, bool, Epoch, BTreeMap<String, Slot>) {
                let (conn, client) = self.connect(device).await;
                let root = self.init(conn, MAP, claimed).await;
                let slots = self.walk(conn, MAP).await;
                let epoch = root.covering_epoch.expect("an epoch is conveyed");
                self.ack(&client, epoch, conn).await;
                (conn, root.full_resync, epoch, slots)
            }

            fn ceiling(&self) -> Epoch {
                self.frontier
                    .reclamation()
                    .prune_ceiling(ClaimScope::Global)
            }

            async fn push(&self, conn: ConnectionId, key: &str, live: &[&str]) {
                Arc::clone(&self.sync)
                    .oneshot(push_entry(make_ctx_conn(conn), MAP, key, live, &[]))
                    .await
                    .expect("a push is answered");
            }

            /// Writes the slot a remove of `gone` leaves, then stamps the
            /// tombstone, in the op path's order.
            async fn remove(&self, key: &str, left: &[&str], gone: &str) -> Epoch {
                seed_or_map(&self.factory, MAP, key, left, &[gone]).await;
                self.frontier.stamp_tombstone(MAP, key, gone)
            }

            async fn prune(&self) {
                prune_epoch_tombstones(&self.frontier, &self.factory, &self.key_writer).await;
            }

            /// The op path over this node's records, frontier and writers.
            fn crdt(&self) -> Arc<CrdtService> {
                let hlc = HLC::new("server".to_string(), Box::new(SystemClock));
                Arc::new(
                    CrdtService::new(
                        Arc::clone(&self.factory),
                        Arc::clone(&self.registry),
                        Arc::new(WriteAdmission::new(
                            Arc::new(SecurityConfig::default()),
                            Arc::new(parking_lot::Mutex::new(hlc)),
                        )),
                        Arc::new(crate::service::domain::query::QueryRegistry::new()),
                        Arc::new(SchemaService::new()),
                    )
                    .with_frontier(Arc::clone(&self.frontier))
                    .with_key_writer(Arc::clone(&self.key_writer)),
                )
            }

            /// Sends `op` over `conn` as one user and returns the frames of its
            /// answer, one word each: `removed X`, `ack 1`.
            async fn send(
                &self,
                crdt: &Arc<CrdtService>,
                conn: ConnectionId,
                op: ClientOp,
            ) -> Vec<String> {
                let mut ctx = make_ctx_conn(conn);
                ctx.service_name = service_names::CRDT;
                ctx.partition_id = Some(hash_to_partition(&op.key));
                ctx.principal = Some(Principal {
                    id: "user".to_string(),
                    roles: Vec::new(),
                    tenant: None,
                    kind: PrincipalKind::User,
                });
                let answer = Arc::clone(crdt)
                    .oneshot(Operation::ClientOp {
                        ctx,
                        payload: ClientOpMessage { payload: op },
                    })
                    .await
                    .expect("the op is accepted");
                let frames = match answer {
                    OperationResponse::Message(frame) => vec![*frame],
                    OperationResponse::Messages(frames) => frames,
                    other => panic!("expected frames, got {other:?}"),
                };
                let word = |frame: Message| match frame {
                    Message::OpAck(ack) => format!("ack {}", ack.payload.last_id),
                    Message::ServerEvent { payload }
                        if payload.event_type == ServerEventType::OR_REMOVE =>
                    {
                        format!("removed {}", payload.or_tag.unwrap_or_default())
                    }
                    other => format!("{other:?}"),
                };
                frames.into_iter().map(word).collect()
            }

            async fn slot(&self, key: &str) -> Slot {
                let (live, tombstones) = stored_or_map(&self.factory, MAP, key).await;
                (live.into_iter().collect(), tombstones.into_iter().collect())
            }

            /// X of `KEY` was removed at epoch 1 and Y kept, another key's
            /// remove opened epoch 2, and "dev-a" has confirmed 2, so the next
            /// prune may take X's tombstone.
            async fn with_x_removed() -> Self {
                let node = Self::fresh();
                assert_eq!(node.remove(KEY, &["Y"], "X").await, 1);
                assert_eq!(node.remove("other", &["O"], "T").await, 2);
                let (conn, a) = node.connect("dev-a").await;
                node.frontier.set_delivered(conn, 2);
                node.ack(&a, 2, conn).await;
                node
            }
        }

        /// A device whose cursor is refused gets a full resync, and the ACK
        /// that ends it admits the device again: it is tracked, its push is
        /// taken and its next connection walks normally.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_refused_device_is_readmitted_by_its_full_resync() {
            let node = Node::with_x_removed().await;
            node.frontier.set_durable_epoch_watermark(2);
            node.prune().await;
            assert_eq!(node.slot(KEY).await, (tags(&["Y"]), tags(&[])), "fixture");

            let (conn, d) = node.connect("dev-d").await;
            let root = node.init(conn, MAP, 0).await;
            assert!(root.full_resync, "fixture: an unknown device is gated");
            assert_eq!(root.covering_epoch, Some(2));
            assert_eq!(node.walk(conn, MAP).await[KEY], (tags(&["Y"]), tags(&[])));
            node.ack(&d, 2, conn).await;
            assert_eq!(
                node.frontier.cursor(&d),
                Some(2),
                "the ACK that ends the full resync tracks the device at the conveyed epoch"
            );

            node.push(conn, "mine", &["Z"]).await;
            assert_eq!(
                node.slot("mine").await.0,
                tags(&["Z"]),
                "a readmitted connection's push is taken"
            );
            let (next, _) = node.connect("dev-d").await;
            assert!(
                !node.init(next, MAP, 2).await.full_resync,
                "the next connection of a readmitted device is not gated"
            );
        }

        /// The store's first prune runs during the walk of a device the server
        /// does not know: its init was answered without the gate, its leaf is
        /// read after X's tombstone went, so it keeps X. Its ACK must not admit
        /// it, or X comes back with its next push.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_first_prune_during_an_unknown_devices_walk_does_not_admit_it() {
            let node = Node::with_x_removed().await;
            let (conn, d) = node.connect("dev-d").await;
            let root = node.init(conn, MAP, 0).await;
            assert!(
                !root.full_resync,
                "fixture: nothing is durable yet, so no gate"
            );
            assert_eq!(root.covering_epoch, Some(2));

            node.frontier.set_durable_epoch_watermark(2);
            node.prune().await;
            assert_eq!(
                node.walk(conn, MAP).await[KEY],
                (tags(&["Y"]), tags(&[])),
                "fixture: the leaf carries no word of X's removal"
            );
            node.ack(&d, 2, conn).await;
            assert!(
                !node.frontier.is_tracked(&d),
                "an ACK after an init answered without the gate tracks nobody once a prune ran"
            );

            let (next, _) = node.connect("dev-d").await;
            assert!(node.init(next, MAP, 2).await.full_resync);
            node.push(next, KEY, &["X", "Y"]).await;
            assert_eq!(node.slot(KEY).await.0, tags(&["Y"]), "X stays gone");
        }

        /// The same with a gated init of a second map in between. That resync
        /// repairs its own map only, so it does not make up for the first one.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_later_gated_init_does_not_make_up_for_an_ungated_one() {
            let node = Node::with_x_removed().await;
            let (conn, d) = node.connect("dev-d").await;
            assert!(!node.init(conn, MAP, 0).await.full_resync, "fixture");
            node.frontier.set_durable_epoch_watermark(2);
            node.prune().await;
            node.walk(conn, MAP).await;
            assert!(
                node.init(conn, "second", 0).await.full_resync,
                "fixture: the first prune switched the gate on"
            );
            node.ack(&d, 2, conn).await;
            assert!(!node.frontier.is_tracked(&d));

            let (next, full, ..) = node.sync("dev-d", 2).await;
            assert!(full, "the next connection is a full resync");
            node.push(next, KEY, &["Y"]).await;
            assert_eq!(node.slot(KEY).await.0, tags(&["Y"]), "X stays gone");
        }

        /// Only an ACK that reaches the epoch noted at the gated init admits: one
        /// before any init and one below it change nothing, so a refused device
        /// cannot hold the prune back at an old epoch.
        #[tokio::test(flavor = "multi_thread")]
        async fn an_ack_below_the_resync_epoch_changes_nothing() {
            let node = Node::with_x_removed().await;
            node.frontier.set_durable_epoch_watermark(2);
            node.prune().await;
            let ceiling = node.ceiling();

            let (conn, d) = node.connect("dev-d").await;
            node.ack(&d, 2, conn).await;
            assert!(!node.frontier.is_tracked(&d), "an ACK before any init");
            assert_eq!(node.init(conn, MAP, 0).await.covering_epoch, Some(2));
            node.ack(&d, 1, conn).await;
            assert!(!node.frontier.is_tracked(&d), "an ACK one below");
            assert_eq!(node.frontier.delivered(conn), 0, "no push is admitted");
            assert_eq!(node.ceiling(), ceiling);
            node.ack(&d, 2, conn).await;
            assert_eq!(node.frontier.cursor(&d), Some(2));
        }

        /// With inits at epochs 5 and 6 the client confirms the minimum over its
        /// maps, so 5 is what admits it, and at 5.
        #[tokio::test(flavor = "multi_thread")]
        async fn two_gated_inits_are_admitted_at_the_lower_epoch() {
            for claimed in [5, 6] {
                let node = Node::with_x_removed().await;
                node.frontier.set_durable_epoch_watermark(2);
                node.prune().await;
                for epoch in 3..=5 {
                    let key = format!("filler{epoch}");
                    assert_eq!(node.remove(&key, &["L"], "T").await, epoch);
                }
                let (conn, d) = node.connect("dev-d").await;
                assert_eq!(node.init(conn, MAP, 0).await.covering_epoch, Some(5));
                assert_eq!(node.remove("late", &["L"], "T").await, 6);
                assert_eq!(node.init(conn, "second", 0).await.covering_epoch, Some(6));
                node.ack(&d, claimed, conn).await;
                assert_eq!(node.frontier.cursor(&d), Some(5), "an ACK of {claimed}");
            }
        }

        /// A device that lost its own state but not its cursor keeps the cursor
        /// and is admitted by its resync like any other.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_regressed_device_keeps_its_cursor_and_is_admitted() {
            let node = Node::with_x_removed().await;
            node.frontier.set_durable_epoch_watermark(2);
            node.prune().await;
            node.sync("dev-d", 0).await;

            let (conn, d) = node.connect("dev-d").await;
            assert!(node.init(conn, MAP, 0).await.full_resync, "fixture");
            node.push(conn, "early", &["E"]).await;
            assert_eq!(node.slot("early").await, Slot::default());
            // The device's cursor moves past the epoch this connection has to reach. Not by a
            // connection that takes the device over: what a displaced one pushes is refused.
            assert_eq!(node.remove("late", &["L"], "T").await, 3);
            node.frontier.set_delivered(ConnectionId(999), 3);
            node.ack(&d, 3, ConnectionId(999)).await;
            assert_eq!(node.frontier.cursor(&d), Some(3), "fixture");

            node.ack(&d, 2, conn).await;
            assert_eq!(node.frontier.cursor(&d), Some(3), "the cursor never falls");
            node.push(conn, "mine", &["Z"]).await;
            assert_eq!(node.slot("mine").await.0, tags(&["Z"]));
        }

        /// A prune that takes the epoch a running resync was noted at refuses the
        /// ACK that ends it; the next connection starts over and succeeds.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_resync_overtaken_by_a_prune_is_refused_and_the_next_one_succeeds() {
            let node = Node::with_x_removed().await;
            node.frontier.set_durable_epoch_watermark(2);
            node.prune().await;
            let (conn, d) = node.connect("dev-d").await;
            assert_eq!(node.init(conn, MAP, 0).await.covering_epoch, Some(2));

            assert_eq!(node.remove("late", &["L"], "T").await, 3);
            node.sync("dev-a", 2).await;
            node.frontier.set_durable_epoch_watermark(3);
            node.prune().await;
            assert_eq!(
                node.slot("other").await.1,
                tags(&[]),
                "fixture: epoch 2 went"
            );

            node.walk(conn, MAP).await;
            node.ack(&d, 2, conn).await;
            assert!(!node.frontier.is_tracked(&d));
            assert_eq!(node.frontier.delivered(conn), 0);

            let (_, full, epoch, _) = node.sync("dev-d", 2).await;
            assert_eq!((full, epoch), (true, 3));
            assert_eq!(node.frontier.cursor(&d), Some(3));
        }

        /// **Fault: the connection is lost after the apply, before the ack.**
        /// Carol's add of X is applied and its ack never reaches her. X is
        /// removed, she falls behind the lag limit, and the prune forgets her
        /// and takes X's tombstone. When she comes back the server says that X
        /// is removed ahead of the ack of her resend, whether the resend or
        /// the init is handled first, so her full resync ends without X, and an
        /// add she made offline is stored. What a client does with these frames
        /// is the client's own test: this rig has none.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_lost_ack_does_not_bring_a_removed_value_back() {
            for resend_first in [true, false] {
                let node = Node::fresh();
                node.frontier.set_forget_lag_epochs(1);
                let crdt = node.crdt();
                seed_or_map(&node.factory, MAP, KEY, &["Y"], &[]).await;
                assert_eq!(node.remove("filler0", &["L"], "T").await, 1);
                node.sync("dev-carol", 0).await;
                let carol = frontier_client_id(None, "dev-carol");
                assert_eq!(node.frontier.cursor(&carol), Some(1), "fixture: tracked");

                let (lost, _) = node.connect("dev-carol").await;
                let add_x = or_add("1", KEY, "X");
                // The answer is dropped with the connection.
                let _ = node.send(&crdt, lost, add_x.clone()).await;
                assert_eq!(node.slot(KEY).await.0, tags(&["X", "Y"]), "fixture");

                let (alice, ..) = node.sync("dev-alice", 0).await;
                let remove_x = ClientOp {
                    or_record: None,
                    or_tag: Some(Some("X".to_string())),
                    id: Some("7".to_string()),
                    op_origin: None,
                    ..add_x.clone()
                };
                node.send(&crdt, alice, remove_x).await;
                for filler in ["filler1", "filler2"] {
                    node.remove(filler, &["L"], "T").await;
                }
                node.sync("dev-alice", 1).await;
                node.frontier.set_durable_epoch_watermark(1_000);
                node.prune().await;
                assert!(!node.frontier.is_tracked(&carol), "fixture: forgotten");
                assert_eq!(node.slot(KEY).await, (tags(&["Y"]), tags(&[])), "fixture");

                let (back, _) = node.connect("dev-carol").await;
                let mut root = None;
                if !resend_first {
                    root = Some(node.init(back, MAP, 1).await);
                }
                let answer = node.send(&crdt, back, add_x).await;
                let root = match root {
                    Some(root) => root,
                    None => node.init(back, MAP, 1).await,
                };
                assert_eq!(
                    answer,
                    ["removed X", "ack 1"],
                    "the answer to the resend, sent first: {resend_first}"
                );
                assert!(root.full_resync, "a forgotten device is resynced");
                assert_eq!(node.walk(back, MAP).await[KEY], (tags(&["Y"]), tags(&[])));
                let epoch = root.covering_epoch.expect("an epoch is conveyed");
                node.ack(&carol, epoch, back).await;
                assert_eq!(node.frontier.cursor(&carol), Some(epoch), "tracked again");
                assert_eq!(
                    node.send(&crdt, back, or_add("2", "mine", "Z")).await,
                    ["ack 2"],
                    "an add the server never saw"
                );

                let (next, full, ..) = node.sync("dev-carol", epoch).await;
                assert!(!full, "the next connection is an ordinary one");
                node.push(next, KEY, &["Y"]).await;
                assert_eq!(node.slot(KEY).await.0, tags(&["Y"]), "X stays gone");
                assert_eq!(node.slot("mine").await.0, tags(&["Z"]));
            }
        }

        fn engine() -> Arc<ProbeEngine<MemKvEngine>> {
            ProbeEngine::new(Arc::new(MemKvEngine::new()))
        }

        /// A store holding a boundary and live records, but neither a tombstone
        /// nor a cursor.
        async fn store_with_boundary(boundary: Epoch) -> Arc<ProbeEngine<MemKvEngine>> {
            let engine = engine();
            let node = Node::start(&engine).await;
            seed_or_map(&node.factory, MAP, KEY, &["Y"], &[]).await;
            let store = EngineMapDataStore::open(Arc::clone(&engine)).expect("open");
            store.raise_prune_boundary(boundary).expect("raise");
            node.frontier.shutdown().await;
            engine
        }

        /// A store that pruned is protected although it holds no tombstone any
        /// more; one that never did resyncs nobody.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_store_that_pruned_gates_without_a_tombstone_in_it() {
            for (boundary, gated) in [(3, true), (1, false)] {
                let engine = store_with_boundary(boundary).await;
                let behind = frontier_client_id(None, "dev-behind");
                seed_cursor(&engine, &behind, 2).await;

                let node = Node::start(&engine).await;
                for (device, claimed) in [("dev-new", 0), ("dev-behind", 2)] {
                    let (conn, _) = node.connect(device).await;
                    let root = node.init(conn, MAP, claimed).await;
                    assert_eq!(root.full_resync, gated, "{device}, boundary {boundary}");
                    if gated {
                        node.push(conn, KEY, &["X"]).await;
                        assert_eq!(node.slot(KEY).await.0, tags(&["Y"]), "{device}");
                    }
                }
                node.frontier.shutdown().await;
            }
        }

        /// Stores `client`'s cursor row as an earlier process left it. By hand: a frontier
        /// takes no ACK below its boundary.
        async fn seed_cursor(
            engine: &Arc<ProbeEngine<MemKvEngine>>,
            client: &ClientId,
            epoch: Epoch,
        ) {
            let row = RecordValue::Lww {
                value: Value::Bytes(epoch.to_be_bytes().to_vec()),
                timestamp: make_timestamp(),
                ttl_ms: None,
            };
            let store = EngineMapDataStore::open(Arc::clone(engine)).expect("open");
            store.add(CURSOR_MAP, client, &row, 0).await.expect("row");
        }

        /// Where every cursor row is lost, the recovery epoch still lies above the
        /// boundary, so one full resync ends with an admission.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_lone_boundary_locks_nobody_out() {
            let engine = store_with_boundary(50).await;
            let node = Node::start(&engine).await;
            let (_, full, epoch, _) = node.sync("dev-d", 7).await;
            assert!(full && epoch > 50, "full {full}, epoch {epoch}");
            assert_eq!(
                node.frontier.cursor(&frontier_client_id(None, "dev-d")),
                Some(epoch)
            );
            let (_, full, ..) = node.sync("dev-d", epoch).await;
            assert!(!full, "the next connection is an ordinary walk");
            node.frontier.shutdown().await;
        }

        /// The row of a device a pass forgot stays when the store refuses its
        /// delete. The boundary refuses that row, and the device comes back
        /// through one resync.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_forgotten_device_whose_row_stayed_is_resynced() {
            let engine = engine();
            let node = Node::start(&engine).await;
            node.frontier.set_forget_lag_epochs(1);
            node.remove("k-one", &["L"], "T").await;
            let first = node.frontier.current_epoch();
            node.sync("dev-d", 0).await;
            for key in ["k-two", "k-three"] {
                node.remove(key, &["L"], "T").await;
            }
            node.sync("dev-a", 0).await;
            node.frontier.quiesce_persists().await;
            engine.refuse_deletes(true);
            node.prune().await;
            node.frontier.quiesce_persists().await;
            engine.refuse_deletes(false);
            let d = frontier_client_id(None, "dev-d");
            assert!(!node.frontier.is_tracked(&d), "the pass forgot it");
            node.frontier.shutdown().await;

            let node = Node::start(&engine).await;
            assert!(
                load_cursor(&engine, &d).await.is_some(),
                "fixture: the row stayed"
            );
            let (_, full, epoch, _) = node.sync("dev-d", first).await;
            assert!(full, "the stale row is refused");
            assert_eq!(
                node.frontier.cursor(&d),
                Some(epoch),
                "the resync admits it"
            );
            node.frontier.shutdown().await;
        }

        async fn load_cursor(
            engine: &Arc<ProbeEngine<MemKvEngine>>,
            client: &ClientId,
        ) -> Option<RecordValue> {
            let store = EngineMapDataStore::open(Arc::clone(engine)).expect("open");
            store.load(CURSOR_MAP, client).await.expect("load")
        }

        /// A reproducible stream of choices.
        struct Choices(u64);

        impl Choices {
            /// A number below `bound`.
            fn below(&mut self, bound: u64) -> u64 {
                self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
                let mut z = self.0;
                z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
                (z ^ (z >> 31)) % bound
            }
        }

        /// Kills the node, keeps `keep` of the commits it had not synced, and
        /// starts another one over what is left. Its store deletes nothing.
        async fn kill_and_start(
            node: Node,
            mem: &Arc<MemKvEngine>,
            keep: usize,
        ) -> (Node, Arc<MemKvEngine>, Arc<ProbeEngine<MemKvEngine>>) {
            let image = Arc::new(mem.crash_image(keep));
            node.frontier.shutdown().await;
            let engine = ProbeEngine::new(Arc::clone(&image));
            engine.refuse_deletes(true);
            (Node::start_with(&engine, LAG).await, image, engine)
        }

        /// The lag limit of the schedules below, in epochs, so that a start finds too many
        /// tombstones to wait for the laggard and gives it up.
        const LAG: u64 = 3;

        /// One schedule: a laggard holds X and Y and goes silent, another device
        /// removes X, and the node is killed inside prune passes until X's
        /// tombstone is gone: the laggard falls behind the lag limit, but its row stays,
        /// so only the boundary tells it from a device in good order. Then it returns
        /// with X and a new add.
        /// Returns how many passes the kill cut and how many kills it took.
        async fn laggard_returns_after_kills(seed: u64) -> (u32, u32) {
            let mut choices = Choices(seed);
            let mut mem = Arc::new(MemKvEngine::new());
            let mut engine = ProbeEngine::new(Arc::clone(&mem));
            engine.refuse_deletes(true);
            let mut node = Node::start_with(&engine, LAG).await;
            node.remove("first", &["L"], "T").await;
            seed_or_map(&node.factory, MAP, KEY, &["X", "Y"], &[]).await;
            let (_, _, laggards_epoch, slots) = node.sync("dev-lag", 0).await;
            assert_eq!(slots[KEY].0, tags(&["X", "Y"]), "fixture");
            node.sync("dev-a", 0).await;
            node.remove(KEY, &["Y"], "X").await;

            let (mut cut, mut kills, mut filler) = (0, 0, 0);
            while !node.slot(KEY).await.1.is_empty() {
                assert!(kills < 40, "seed {seed}: X's tombstone is never pruned");
                for _ in 0..=choices.below(3) {
                    filler += 1;
                    node.remove(&format!("filler{filler}"), &["L"], "T").await;
                }
                node.sync("dev-a", node.frontier.current_epoch()).await;
                node.frontier.quiesce_persists().await;
                // What a prune may lose is the prune, not the removes before it.
                crate::storage::datastores::kv_engine::KvEngine::sync(&*mem).expect("sync");
                let dies_after = choices.below(8);
                if dies_after < 6 {
                    mem.arm_death(mem.calls_so_far() + dies_after);
                }
                let before = mem.calls_so_far();
                node.prune().await;
                cut += u32::from(mem.calls_so_far() > before + dies_after && dies_after < 6);
                let keep = usize::try_from(choices.below(8)).expect("small");
                (node, mem, engine) = kill_and_start(node, &mem, keep).await;
                kills += 1;
            }
            assert!(
                load_cursor(&engine, &frontier_client_id(None, "dev-lag"))
                    .await
                    .is_some(),
                "seed {seed}, fixture: the laggard's row is still there"
            );
            // Its lag would have it refused as well. Only the boundary may do that here.
            node.frontier
                .set_forget_lag_epochs(DEFAULT_FORGET_LAG_EPOCHS);

            let (conn, d) = node.connect("dev-lag").await;
            node.push(conn, KEY, &["X", "Y"]).await;
            assert_eq!(
                node.slot(KEY).await.0,
                tags(&["Y"]),
                "seed {seed}: X came back before the resync"
            );
            let root = node.init(conn, MAP, laggards_epoch).await;
            if !root.full_resync {
                // A device in good order pushes what it holds.
                node.push(conn, KEY, &["X", "Y"]).await;
            }
            assert_eq!(
                node.slot(KEY).await.0,
                tags(&["Y"]),
                "seed {seed}: X came back"
            );
            assert!(root.full_resync, "seed {seed}");
            let held = node.walk(conn, MAP).await;
            assert_eq!(
                held[KEY].0,
                tags(&["Y"]),
                "seed {seed}: X is gone on the device"
            );
            node.ack(&d, root.covering_epoch.expect("epoch"), conn)
                .await;
            assert!(node.frontier.is_tracked(&d), "seed {seed}");
            node.push(conn, "mine", &["Z"]).await;
            assert_eq!(node.slot("mine").await.0, tags(&["Z"]), "seed {seed}");
            node.frontier.shutdown().await;
            (cut, kills)
        }

        /// A node killed at random points of its prune passes, over the same
        /// store each time: the removed value never comes back with the device
        /// that was away, and that device is back in good order afterwards.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_removed_value_stays_removed_across_node_kills() {
            let (mut cut, mut kills) = (0, 0);
            for seed in 0..200 {
                let (c, k) = laggard_returns_after_kills(seed).await;
                cut += c;
                kills += k;
            }
            assert!(
                cut > 100,
                "fixture: {cut} of {kills} passes were cut by a kill"
            );
        }

        /// The old connection of a device that was taken over and admitted again on the new
        /// one still holds a removed value, and its push comes late.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_displaced_connections_push_changes_nothing() {
            let node = Node::with_x_removed().await;
            let (old, _) = node.connect("dev-d").await;
            assert!(!node.init(old, MAP, 0).await.full_resync, "fixture");
            node.frontier.set_durable_epoch_watermark(2);
            node.prune().await;
            node.push(old, KEY, &["X", "Y"]).await;
            assert_eq!(node.slot(KEY).await.0, tags(&["Y"]), "unknown: refused");

            let (new, full, ..) = node.sync("dev-d", 0).await;
            assert!(full, "fixture: admitted by a full resync");
            node.push(old, KEY, &["X", "Y"]).await;
            assert_eq!(node.slot(KEY).await.0, tags(&["Y"]), "X stays gone");
            node.push(new, "mine", &["Z"]).await;
            assert_eq!(node.slot("mine").await.0, tags(&["Z"]), "the owner's push");
        }

        /// **Fault: a node kill with more tombstones stored than absent devices are waited
        /// for.** A device whose cursor the last process honoured is resynced, the value it
        /// still holds does not come back, and it is in good order afterwards.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_start_above_the_limit_resyncs_the_devices_that_were_away() {
            let mem = Arc::new(MemKvEngine::new());
            let node = Node::start_with(&ProbeEngine::new(Arc::clone(&mem)), LAG).await;
            seed_or_map(&node.factory, MAP, KEY, &["X", "Y"], &[]).await;
            let (_, _, confirmed, _) = node.sync("dev-lag", 0).await;
            node.remove(KEY, &["Y"], "X").await;
            for n in 0..5 {
                node.remove(&format!("filler{n}"), &["L"], "T").await;
            }
            node.frontier.quiesce_persists().await;
            crate::storage::datastores::kv_engine::KvEngine::sync(&*mem).expect("sync");
            let (node, ..) = kill_and_start(node, &mem, 0).await;

            node.sync("dev-a", 0).await;
            node.prune().await;
            assert_eq!(node.slot(KEY).await, (tags(&["Y"]), tags(&[])), "pruned");
            let (conn, d) = node.connect("dev-lag").await;
            assert!(!node.frontier.is_tracked(&d), "the old cursor is refused");
            node.push(conn, KEY, &["X", "Y"]).await;
            let root = node.init(conn, MAP, confirmed).await;
            assert!(root.full_resync);
            assert_eq!(node.slot(KEY).await.0, tags(&["Y"]), "X stays gone");
            node.ack(&d, root.covering_epoch.expect("epoch"), conn)
                .await;
            assert!(node.frontier.is_tracked(&d));
            node.frontier.shutdown().await;
        }

        /// One schedule: Carol adds X and is cut off before the ack, Alice removes X and
        /// confirms every epoch, and the node is killed inside prune passes. Then Carol sends
        /// X again, and an add she made offline. Returns whether her pin's row was lost, and
        /// whether X came back.
        #[allow(clippy::too_many_lines)] // one schedule, read from top to bottom
        async fn carol_returns_after_kills(seed: u64) -> (bool, bool) {
            let mut choices = Choices(seed);
            let [had_confirmed, lose_the_row, resend_first] =
                [2, 4, 2].map(|of| choices.below(of) == 0);
            let mut mem = Arc::new(MemKvEngine::new());
            let mut node = Node::start(&ProbeEngine::new(Arc::clone(&mem))).await;
            let mut crdt = node.crdt();
            let carol = frontier_client_id(None, "dev-carol");
            seed_or_map(&node.factory, MAP, KEY, &["Y"], &[]).await;
            node.sync("dev-alice", 0).await;
            if had_confirmed {
                node.sync("dev-carol", 0).await;
            }
            for n in 0..choices.below(3) {
                node.remove(&format!("early{n}"), &["L"], "T").await;
            }
            let (cut_off, _) = node.connect("dev-carol").await;
            let add_x = or_add("1", KEY, "X");
            let _ = node.send(&crdt, cut_off, add_x.clone()).await;
            assert_eq!(node.slot(KEY).await.0, tags(&["X", "Y"]), "fixture");
            node.frontier.remove_connection(cut_off);
            let remove_x = ClientOp {
                or_record: None,
                or_tag: Some(Some("X".to_string())),
                id: Some("7".to_string()),
                op_origin: None,
                ..add_x.clone()
            };
            let (alice, _) = node.connect("dev-alice").await;
            node.send(&crdt, alice, remove_x).await;

            let row_lost = lose_the_row && !had_confirmed;
            let mut filler = 0;
            for kill in 0..=choices.below(4) {
                for _ in 0..=choices.below(3) {
                    filler += 1;
                    node.remove(&format!("filler{filler}"), &["L"], "T").await;
                }
                node.sync("dev-alice", node.frontier.current_epoch()).await;
                node.frontier.quiesce_persists().await;
                crate::storage::datastores::kv_engine::KvEngine::sync(&*mem).expect("sync");
                let dies_after = choices.below(8);
                if dies_after < 6 {
                    mem.arm_death(mem.calls_so_far() + dies_after);
                }
                node.prune().await;
                let keep = usize::try_from(choices.below(8)).expect("small");
                mem = Arc::new(mem.crash_image(keep));
                node.frontier.shutdown().await;
                let engine = ProbeEngine::new(Arc::clone(&mem));
                if row_lost && kill == 0 {
                    let store = EngineMapDataStore::open(Arc::clone(&engine)).expect("open");
                    store.remove(CURSOR_MAP, &carol, 0).await.expect("remove");
                }
                node = Node::start(&engine).await;
                crdt = node.crdt();
                // A pass of the new process, with the others past the recovery epoch.
                node.sync("dev-alice", node.frontier.current_epoch()).await;
                node.prune().await;
                assert!(
                    row_lost || node.slot(KEY).await.1.contains("X"),
                    "seed {seed}: X's tombstone did not wait for Carol"
                );
            }

            let (back, _) = node.connect("dev-carol").await;
            let mut root = None;
            if !resend_first {
                root = Some(node.init(back, MAP, 0).await);
            }
            let answer = node.send(&crdt, back, add_x).await;
            let root = match root {
                Some(root) => root,
                None => node.init(back, MAP, 0).await,
            };
            let came_back = node.slot(KEY).await.0.contains("X");
            if !came_back {
                assert_eq!(answer, ["removed X", "ack 1"], "seed {seed}");
            }
            assert_eq!(
                node.send(&crdt, back, or_add("2", "mine", "Z")).await,
                ["ack 2"],
                "seed {seed}: a genuine add"
            );
            node.walk(back, MAP).await;
            node.ack(&carol, root.covering_epoch.expect("epoch"), back)
                .await;
            assert!(node.frontier.is_tracked(&carol), "seed {seed}");
            assert_eq!(node.slot("mine").await.0, tags(&["Z"]), "seed {seed}");
            if !came_back {
                node.push(back, KEY, &["X", "Y"]).await;
                assert_eq!(node.slot(KEY).await.0, tags(&["Y"]), "seed {seed}: pushed");
                // Everybody has seen the remove, so its tombstone goes.
                node.remove("last", &["L"], "T").await;
                for device in ["dev-carol", "dev-alice"] {
                    node.sync(device, node.frontier.current_epoch()).await;
                }
                node.prune().await;
                assert_eq!(
                    node.slot(KEY).await,
                    (tags(&["Y"]), tags(&[])),
                    "seed {seed}: the tombstone waits for nobody any more"
                );
            }
            node.frontier.shutdown().await;
            (row_lost, came_back)
        }

        /// **Fault: a node killed at random points while the device that added X is away.** Its
        /// resend does not bring X back, whether it had confirmed an epoch before or not. The
        /// one exception is counted: a device without a cursor whose pin was not on disk when
        /// the node died.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_node_killed_while_the_device_is_away_brings_nothing_back() {
            let (mut lost, mut revived) = (Vec::new(), Vec::new());
            for seed in 0..200 {
                let (row_lost, came_back) = carol_returns_after_kills(seed).await;
                assert!(row_lost || !came_back, "seed {seed}: X came back");
                if row_lost {
                    lost.push(seed);
                }
                if came_back {
                    revived.push(seed);
                }
            }
            println!(
                "schedules in which the pin's row was lost: {lost:?}; X came back in {revived:?}"
            );
            assert!(
                (10..50).contains(&lost.len()) && !revived.is_empty(),
                "fixture: {} of 200 schedules lost the row, X came back in {}",
                lost.len(),
                revived.len()
            );
        }
    }
}
