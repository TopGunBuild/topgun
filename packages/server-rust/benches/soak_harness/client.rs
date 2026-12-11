//! Minimal WebSocket client for the soak harness.
//!
//! Connects to the real out-of-process `topgun-server`, completes the JWT auth
//! handshake, and exposes the four operations the soak loop needs:
//!
//! - `write_lww` — PUT an LWW record and wait for `OP_ACK` (durable write).
//! - `read_all` — `QUERY_SUB` with an empty query → full map snapshot, used by
//!   the convergence verifier to read every key back.
//! - `merkle_root` — `SYNC_INIT` → `SYNC_RESP_ROOT`, the single-`u32` Merkle
//!   fingerprint compared across clients and across a crash/recovery boundary.
//!
//! Unlike the load harness `ConnectionPool`, a `SoakClient` owns a single
//! connection that is opened and dropped repeatedly by the churn driver, so the
//! type is deliberately small and cheap to construct.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use futures_util::{SinkExt, StreamExt};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde::{Deserialize, Serialize};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use topgun_core::hlc::{LWWRecord, ORMapRecord, Timestamp};
use topgun_core::messages::{
    AuthMessage, ClientApplyAckMessage, ClientOp, MerkleReqBucketMessage, MerkleReqBucketPayload,
    Message, ORMapMerkleReqBucket, ORMapMerkleReqBucketPayload, ORMapSyncInit, OpBatchMessage,
    OpBatchPayload, Query, QuerySubMessage, QuerySubPayload, QueryUnsubMessage, QueryUnsubPayload,
    SyncInitMessage, WriteConcern,
};

use crate::or_noloss::observed_values;

type Ws = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

/// How long a single request/response exchange may take before giving up.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// JWT claims for a soak connection. Mirrors the load harness shape so the same
/// `JWT_SECRET=test-e2e-secret` validates.
#[derive(Debug, Serialize, Deserialize)]
struct SoakClaims {
    sub: String,
    iat: u64,
    exp: u64,
}

/// A single authenticated WebSocket connection to the soak server.
pub struct SoakClient {
    ws: Ws,
    /// Stable subject id, reused for log correlation.
    user: String,
    /// Server-issued device credential captured from `AUTH_ACK`, if any. A
    /// tracked replica presents this on every reconnect so the server re-binds
    /// the SAME `(principal, deviceId)` identity across a kill -9 cycle instead
    /// of minting a fresh, forgotten one — the identity the server's per-device
    /// causal frontier keys its low-water-mark on.
    device_token: Option<String>,
    /// Highest covering epoch this client has ACKed via `ClientApplyAck` on
    /// this connection, reported back as `claimed_epoch` on the next OR-Map
    /// sync-init so a regressed replica claim can be detected server-side.
    last_applied_cursor: Option<u64>,
}

impl SoakClient {
    /// Open a connection to `addr` and complete the auth handshake as
    /// `soak-user-{user_idx}`. Not identity-tracked across reconnects — each
    /// call presents no prior device token, so the server may mint a new
    /// device identity. Use [`Self::connect_tracked`] for a replica that must
    /// keep a stable identity across reconnects (soak's tombstone-prune LWM
    /// driver).
    pub async fn connect(addr: SocketAddr, user_idx: usize, jwt_secret: &str) -> Result<Self> {
        Self::connect_tracked(addr, user_idx, jwt_secret, None).await
    }

    /// Open a connection as a **tracked** replica: presents `device_token`
    /// (captured from a prior `AUTH_ACK` on this same logical replica, if
    /// any) so the server re-binds the same `(principal, deviceId)` identity
    /// instead of minting a fresh one on every reconnect. This is what lets
    /// the server's per-device confirmed-apply cursor accumulate across a
    /// churn driver's repeated kill -9 / reconnect cycles, rather than
    /// resetting to a fresh, forgotten replica every time.
    ///
    /// `AUTH_ACK.deviceToken` is populated ONLY on a fresh mint/rotation; a
    /// plain re-bind of an already-valid presented token omits it (`None`).
    /// The already-stored token is therefore never clobbered by an ack that
    /// omits it — only overwritten when the server actually mints or rotates
    /// one.
    pub async fn connect_tracked(
        addr: SocketAddr,
        user_idx: usize,
        jwt_secret: &str,
        device_token: Option<String>,
    ) -> Result<Self> {
        let url = format!("ws://{addr}/ws");
        let (mut ws, _resp) = tokio_tungstenite::connect_async(&url)
            .await
            .map_err(|e| anyhow!("user {user_idx}: ws connect failed: {e}"))?;

        // AUTH_REQUIRED → AUTH(jwt, device_token) → AUTH_ACK
        let _auth_required = recv_decoded(&mut ws, "AUTH_REQUIRED").await?;

        let token = generate_jwt(user_idx, jwt_secret)?;
        let auth = Message::Auth(AuthMessage {
            token,
            protocol_version: None,
            device_token: device_token.clone(),
        });
        send_encoded(&mut ws, &auth).await?;

        let mut resolved_token = device_token;
        match recv_decoded(&mut ws, "AUTH_ACK").await? {
            Message::AuthAck(ack) => {
                // Persist-once: never overwrite an already-stored token with the
                // `None` a plain re-bind sends — that would silently re-mint a
                // fresh, forgotten replica identity and defeat cursor accumulation.
                if let Some(tok) = ack.device_token {
                    resolved_token = Some(tok);
                }
            }
            Message::AuthFail(fail) => {
                let reason = fail.error.unwrap_or_else(|| "unknown".to_string());
                bail!("user {user_idx}: auth failed: {reason}");
            }
            other => bail!("user {user_idx}: expected AUTH_ACK, got {other:?}"),
        }

        Ok(Self {
            ws,
            user: format!("soak-{user_idx}"),
            device_token: resolved_token,
            last_applied_cursor: None,
        })
    }

    /// The server-issued device credential captured from `AUTH_ACK`, if any.
    /// The churn driver reads this before dropping a connection and passes it
    /// to the next [`Self::connect_tracked`] call so the replica identity
    /// survives a kill -9 / reconnect cycle.
    pub fn device_token(&self) -> Option<&str> {
        self.device_token.as_deref()
    }

    /// The highest covering epoch this replica has ACKed. The driver reads it
    /// before a reconnect and re-seeds it via [`Self::resume_from_cursor`] on the
    /// fresh connection, so the first post-reconnect `ORMAP_SYNC_INIT` presents
    /// the replica's TRUE last-applied cursor as `claimed_epoch` rather than a
    /// spurious `None`. Presenting `None` after a reconnect would, under active
    /// split-brain protection, fail-closed gate this replica's sync — pinning the
    /// fleet-wide low-water-mark and starving the very prune this harness drives.
    pub fn last_applied_cursor(&self) -> Option<u64> {
        self.last_applied_cursor
    }

    /// Re-seed the last-applied cursor onto a freshly reconnected replica so its
    /// next `confirm_apply` claims the epoch it had already reached, keeping the
    /// server-side causal frontier monotonic across a reconnect.
    pub fn resume_from_cursor(&mut self, cursor: Option<u64>) {
        if cursor.is_some() {
            self.last_applied_cursor = cursor;
        }
    }

    /// PUT `value` at `map`/`key` with `APPLIED` write concern and wait for the
    /// `OP_ACK`. The `(millis, counter)` pair must be monotonically increasing
    /// per key so Last-Write-Wins keeps the latest value; the caller owns that.
    pub async fn write_lww(
        &mut self,
        map: &str,
        key: &str,
        value: i64,
        millis: u64,
        counter: u32,
    ) -> Result<()> {
        let record = LWWRecord {
            value: Some(rmpv::Value::Map(vec![(
                rmpv::Value::from("v"),
                rmpv::Value::from(value),
            )])),
            timestamp: Timestamp {
                millis,
                counter,
                node_id: self.user.clone(),
            },
            ttl_ms: None,
        };
        let op = ClientOp {
            map_name: map.to_string(),
            key: key.to_string(),
            op_type: Some("PUT".to_string()),
            record: Some(Some(record)),
            ..Default::default()
        };
        self.send_op_await_ack(op).await
    }

    /// Add an OR-Map tag at `map`/`key`. Paired with `or_remove`, this drives
    /// per-key tombstone accumulation — the unbounded-growth memory candidate
    /// the soak watches (TODO-479/480). Waits for `OP_ACK`.
    pub async fn or_add(
        &mut self,
        map: &str,
        key: &str,
        tag: &str,
        value: i64,
        millis: u64,
        counter: u32,
    ) -> Result<()> {
        let or_record = ORMapRecord {
            value: rmpv::Value::from(value),
            timestamp: Timestamp {
                millis,
                counter,
                node_id: self.user.clone(),
            },
            tag: tag.to_string(),
            ttl_ms: None,
        };
        let op = ClientOp {
            map_name: map.to_string(),
            key: key.to_string(),
            or_record: Some(Some(or_record)),
            ..Default::default()
        };
        self.send_op_await_ack(op).await
    }

    /// Remove an OR-Map tag previously added at `map`/`key`, appending a
    /// tombstone server-side. Waits for `OP_ACK`.
    pub async fn or_remove(&mut self, map: &str, key: &str, tag: &str) -> Result<()> {
        let op = ClientOp {
            map_name: map.to_string(),
            key: key.to_string(),
            or_tag: Some(Some(tag.to_string())),
            ..Default::default()
        };
        self.send_op_await_ack(op).await
    }

    /// Send a single op in an `APPLIED` batch and wait for its `OP_ACK`.
    async fn send_op_await_ack(&mut self, op: ClientOp) -> Result<()> {
        let msg = Message::OpBatch(OpBatchMessage {
            payload: OpBatchPayload {
                ops: vec![op],
                write_concern: Some(WriteConcern::APPLIED),
                timeout: Some(5000),
                op_origin_floors: None,
            },
        });
        send_encoded(&mut self.ws, &msg).await?;
        match recv_decoded(&mut self.ws, "OP_ACK").await? {
            Message::OpAck(_) => Ok(()),
            Message::OpRejected(r) => bail!("op rejected: {}", r.payload.reason),
            other => bail!("expected OP_ACK, got {other:?}"),
        }
    }

    /// Read every record of `map` back via an empty `QUERY_SUB`, returning a
    /// `key -> v` map. Values are decoded from the `{ "v": <int> }` shape the
    /// soak writes. Unsubscribes afterwards so the live subscription does not
    /// leak across repeated checkpoint reads.
    pub async fn read_all(&mut self, map: &str) -> Result<HashMap<String, i64>> {
        let query_id = format!("soak-read-{}-{map}", self.user);
        let sub = Message::QuerySub(QuerySubMessage {
            payload: QuerySubPayload {
                query_id: query_id.clone(),
                map_name: map.to_string(),
                query: Query::default(),
                fields: None,
                snapshot_only: false,
            },
        });
        send_encoded(&mut self.ws, &sub).await?;

        let resp = recv_decoded(&mut self.ws, "QUERY_RESP").await?;
        let Message::QueryResp(qr) = resp else {
            bail!("expected QUERY_RESP, got {resp:?}");
        };

        if qr.payload.has_more == Some(true) {
            bail!(
                "QUERY_RESP for '{map}' was paginated (has_more) — soak keyspace exceeds the \
                 single-page max_query_records cap; lower --keyspace"
            );
        }

        let mut out = HashMap::with_capacity(qr.payload.results.len());
        for entry in qr.payload.results {
            if let Some(v) = extract_v(&entry.value) {
                out.insert(entry.key, v);
            }
        }

        // Best-effort unsubscribe; ignore the (rare) send error on a dying conn.
        let unsub = Message::QueryUnsub(QueryUnsubMessage {
            payload: QueryUnsubPayload { query_id },
        });
        let _ = send_encoded(&mut self.ws, &unsub).await;

        Ok(out)
    }

    /// Reconstruct every LWW key→value pair for `map` by walking the server's
    /// Merkle tree the way a reconnecting delta-sync client does: `SYNC_INIT`
    /// root → `MerkleReqBucket` drill-down → `SYNC_RESP_LEAF`. Each leaf record
    /// is served by the server via the single-key lazy-load in
    /// `RecordStore::get`, so this reads back durable-but-non-resident records
    /// **without** the full-scan query path (`read_all`).
    ///
    /// This is the read path the persistent Merkle index makes correct after a
    /// restart: with the index seeded from the datastore, the tree exposes the
    /// durable leaves and each leaf fetch lazy-loads its value from redb. It is
    /// the machine check for the convergence claim — a matching root hash alone
    /// does not prove the values can actually be pulled back.
    pub async fn delta_sync_all(&mut self, map: &str) -> Result<HashMap<String, i64>> {
        let mut out = HashMap::new();

        // An empty map answers `MerkleReqBucket("")` with no message (the server
        // returns `Empty`), which would wedge the walk on the request timeout.
        // Root 0 ⇒ no leaves to pull, so return early.
        if self.merkle_root(map).await? == 0 {
            return Ok(out);
        }

        // Aggregate-mode DFS. In aggregate mode the server returns single-char
        // trie children, so the next path is `path + child`; we never send a
        // partition-prefixed path, so the server stays in aggregate mode and a
        // non-empty subtree always answers with buckets or a leaf (never the
        // hang-inducing empty response).
        let mut stack = vec![String::new()];
        let mut visited = 0usize;
        while let Some(path) = stack.pop() {
            visited += 1;
            if visited > 100_000 {
                bail!("delta-sync walk for '{map}' exceeded 100k nodes — aborting");
            }
            let req = Message::MerkleReqBucket(MerkleReqBucketMessage {
                payload: MerkleReqBucketPayload {
                    map_name: map.to_string(),
                    path: path.clone(),
                },
            });
            send_encoded(&mut self.ws, &req).await?;
            match recv_decoded(&mut self.ws, "SYNC_RESP_BUCKETS|SYNC_RESP_LEAF").await? {
                Message::SyncRespBuckets(b) => {
                    for child in b.payload.buckets.keys() {
                        stack.push(format!("{path}{child}"));
                    }
                }
                Message::SyncRespLeaf(l) => {
                    for rec in l.payload.records {
                        if let Some(v) = rec.record.value.as_ref().and_then(extract_v) {
                            out.insert(rec.key, v);
                        }
                    }
                }
                other => {
                    bail!("delta-sync: expected SYNC_RESP_BUCKETS or SYNC_RESP_LEAF, got {other:?}")
                }
            }
        }
        Ok(out)
    }

    /// Reconstruct every OR-Map key's **observed value set** (the rendered value
    /// of each active, non-tombstoned record) for `map` by walking the server's
    /// OR-Map Merkle tree the way a reconnecting OR-Map sync client does:
    /// `ORMAP_SYNC_INIT` root → `ORMAP_MERKLE_REQ_BUCKET` aggregate-mode drill-down
    /// → `ORMAP_SYNC_RESP_LEAF`. This is the OR-Map analogue of `delta_sync_all`:
    /// it proves the durable OR-Map content can be pulled back after a crash, not
    /// merely that a root hash matched. Reuses the existing OR-Map sync protocol —
    /// no new wire type.
    ///
    /// The set is keyed on record VALUE rather than tag because a record may sit
    /// under a server-minted tag rather than the client's (an inadmissible client
    /// tag, or a record an earlier server stored); the value is stored verbatim and
    /// is the identity that survives every server version and crash recovery (see
    /// `observed_values`).
    ///
    /// Keys whose observed set is empty (e.g. a fully-tombstoned churn key) are
    /// omitted; only keys with at least one observed value appear in the result.
    pub async fn ormap_read_all(&mut self, map: &str) -> Result<HashMap<String, HashSet<String>>> {
        let mut out: HashMap<String, HashSet<String>> = HashMap::new();

        // `ORMAP_SYNC_INIT` builds (or reuses) this connection's Merkle session
        // and returns the OR-Map root. Root 0 ⇒ empty OR-Map: the bucket walk
        // would wedge on the empty-path response, so return early (parity with
        // `delta_sync_all`'s root==0 guard). The client root/bucket fields are
        // ignored by the server, which answers from its own state.
        let init = Message::ORMapSyncInit(ORMapSyncInit {
            map_name: map.to_string(),
            root_hash: 0,
            bucket_hashes: HashMap::new(),
            last_sync_timestamp: None,
            claimed_epoch: None,
        });
        send_encoded(&mut self.ws, &init).await?;
        let root = match recv_decoded(&mut self.ws, "ORMAP_SYNC_RESP_ROOT").await? {
            Message::ORMapSyncRespRoot(r) => r.payload.root_hash,
            other => bail!("expected ORMAP_SYNC_RESP_ROOT, got {other:?}"),
        };
        if root == 0 {
            return Ok(out);
        }

        // Aggregate-mode DFS over single-char trie children, identical in shape
        // to `delta_sync_all`: we only descend into children the server reported,
        // so a pushed path always answers with buckets or a leaf, never the
        // hang-inducing empty response.
        let mut stack = vec![String::new()];
        let mut visited = 0usize;
        while let Some(path) = stack.pop() {
            visited += 1;
            if visited > 100_000 {
                bail!("ormap-read walk for '{map}' exceeded 100k nodes — aborting");
            }
            let req = Message::ORMapMerkleReqBucket(ORMapMerkleReqBucket {
                payload: ORMapMerkleReqBucketPayload {
                    map_name: map.to_string(),
                    path: path.clone(),
                },
            });
            send_encoded(&mut self.ws, &req).await?;
            match recv_decoded(&mut self.ws, "ORMAP_SYNC_RESP_BUCKETS|ORMAP_SYNC_RESP_LEAF").await?
            {
                Message::ORMapSyncRespBuckets(b) => {
                    for child in b.payload.buckets.keys() {
                        stack.push(format!("{path}{child}"));
                    }
                }
                Message::ORMapSyncRespLeaf(l) => {
                    for entry in l.payload.entries {
                        // Key the recovered set on record VALUE, not tag: a record
                        // may sit under a server-minted tag rather than the client's
                        // (see `observed_values`). The value is stored verbatim and is
                        // what the no-loss ledger reconciles.
                        let observed = observed_values(&entry);
                        if !observed.is_empty() {
                            out.entry(entry.key).or_default().extend(observed);
                        }
                    }
                }
                other => bail!(
                    "ormap-read: expected ORMAP_SYNC_RESP_BUCKETS or ORMAP_SYNC_RESP_LEAF, got \
                     {other:?}"
                ),
            }
        }
        Ok(out)
    }

    /// Fetch the server's Merkle root hash for `map` via `SYNC_INIT`. Two
    /// clients reading the same single-node server must agree; the value must
    /// also be identical before a quiesced `kill -9` and after WAL recovery.
    pub async fn merkle_root(&mut self, map: &str) -> Result<u32> {
        let init = Message::SyncInit(SyncInitMessage {
            map_name: map.to_string(),
            last_sync_timestamp: None,
        });
        send_encoded(&mut self.ws, &init).await?;

        match recv_decoded(&mut self.ws, "SYNC_RESP_ROOT").await? {
            Message::SyncRespRoot(r) => Ok(r.payload.root_hash),
            other => bail!("expected SYNC_RESP_ROOT, got {other:?}"),
        }
    }

    /// Run one confirm-apply round for `map`: an `ORMAP_SYNC_INIT` round trip
    /// both (re-)establishes this connection's OR-Map sync session and
    /// carries back the server's current `covering_epoch` (the "root"
    /// response also serves as the resubscribe step after a reconnect — there
    /// is no separate subscribe message). If the server has a covering epoch
    /// to confirm, ACK it via `ClientApplyAck`; this is what advances the
    /// server's per-device causal frontier and, fleet-wide, the low-water-mark
    /// that licenses OR-Map tombstone pruning.
    ///
    /// `covering_epoch` is `None` when the server has stamped no tombstone yet
    /// — there is nothing to confirm, so the ack is skipped entirely rather
    /// than sending a placeholder `cursor: 0` (which would falsely claim epoch
    /// 0 is durably applied). Returns the epoch that was ACKed, or `None` if
    /// the round skipped the ack.
    pub async fn confirm_apply(&mut self, map: &str) -> Result<Option<u64>> {
        let init = Message::ORMapSyncInit(ORMapSyncInit {
            map_name: map.to_string(),
            root_hash: 0,
            bucket_hashes: HashMap::new(),
            last_sync_timestamp: None,
            claimed_epoch: self.last_applied_cursor,
        });
        send_encoded(&mut self.ws, &init).await?;

        let covering_epoch = match recv_decoded(&mut self.ws, "ORMAP_SYNC_RESP_ROOT").await? {
            Message::ORMapSyncRespRoot(r) => r.payload.covering_epoch,
            other => bail!("expected ORMAP_SYNC_RESP_ROOT, got {other:?}"),
        };

        let Some(epoch) = covering_epoch else {
            return Ok(None);
        };

        // The server does not reply to `ClientApplyAck` — it is handled inline
        // on the read loop with no ack-of-ack (see `handle_client_apply_ack`).
        let ack = Message::ClientApplyAck(ClientApplyAckMessage { cursor: epoch });
        send_encoded(&mut self.ws, &ack).await?;
        self.last_applied_cursor = Some(epoch);
        Ok(Some(epoch))
    }
}

/// Decode the soak value shape `{ "v": <int> }` back to an `i64`.
fn extract_v(value: &rmpv::Value) -> Option<i64> {
    value
        .as_map()?
        .iter()
        .find(|(k, _)| k.as_str() == Some("v"))
        .and_then(|(_, v)| v.as_i64())
}

/// Send a `Message` as a binary MsgPack frame.
async fn send_encoded(ws: &mut Ws, msg: &Message) -> Result<()> {
    let bytes = rmp_serde::to_vec_named(msg).map_err(|e| anyhow!("encode failed: {e}"))?;
    ws.send(WsMessage::Binary(bytes.into()))
        .await
        .map_err(|e| anyhow!("ws send failed: {e}"))
}

/// Receive the next decodable `Message`, skipping control frames and unrelated
/// server pushes (e.g. `QUERY_UPDATE`, `SERVER_EVENT`) until a frame decodes to
/// a `Message`. `what` names the awaited message for error context. Bounded by
/// `REQUEST_TIMEOUT` so a wedged server surfaces as an error, not a hang.
/// True for server-initiated broadcast pushes that arrive asynchronously on a
/// connection with a live subscription (a `QUERY_SUB` is one), independent of
/// any request the harness issued. No request-response path here ever awaits
/// these, so `recv_decoded` skips them while waiting for the actual reply.
fn is_unsolicited_push(msg: &Message) -> bool {
    matches!(
        msg,
        Message::ServerEvent { .. }
            | Message::ServerBatchEvent { .. }
            | Message::QueryUpdate { .. }
            | Message::JournalEvent { .. }
    )
}

async fn recv_decoded(ws: &mut Ws, what: &str) -> Result<Message> {
    let deadline = tokio::time::Instant::now() + REQUEST_TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            bail!("timed out waiting for {what}");
        }
        let frame = match tokio::time::timeout(remaining, ws.next()).await {
            Ok(Some(Ok(frame))) => frame,
            Ok(Some(Err(e))) => bail!("ws error while waiting for {what}: {e}"),
            Ok(None) => bail!("connection closed while waiting for {what}"),
            Err(_) => bail!("timed out waiting for {what}"),
        };
        match frame {
            WsMessage::Binary(data) => {
                if let Ok(msg) = rmp_serde::from_slice::<Message>(&data) {
                    if is_unsolicited_push(&msg) {
                        // A `QUERY_SUB` registers a live subscription, so the server
                        // can push live `ServerEvent` deltas on this connection that
                        // interleave with — or arrive before — the request-response
                        // reply we are waiting for (residual in-flight writes can
                        // still land during a quiesce window under heavy churn).
                        // These are never the awaited reply; skip and keep reading.
                        continue;
                    }
                    return Ok(msg);
                }
                // Undecodable frame — skip and keep waiting.
            }
            WsMessage::Text(text) => {
                if let Ok(msg) = rmp_serde::from_slice::<Message>(text.as_bytes()) {
                    if is_unsolicited_push(&msg) {
                        continue;
                    }
                    return Ok(msg);
                }
            }
            WsMessage::Close(_) => bail!("server closed connection while waiting for {what}"),
            WsMessage::Ping(_) | WsMessage::Pong(_) | WsMessage::Frame(_) => {}
        }
    }
}

/// Mint an HS256 JWT for `soak-user-{idx}` valid for one hour.
fn generate_jwt(idx: usize, jwt_secret: &str) -> Result<String> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| anyhow!("system time error: {e}"))?
        .as_secs();
    let claims = SoakClaims {
        sub: format!("soak-user-{idx}"),
        iat: now,
        exp: now + 3600,
    };
    jsonwebtoken::encode(
        &Header::new(Algorithm::HS256),
        &claims,
        &EncodingKey::from_secret(jwt_secret.as_bytes()),
    )
    .map_err(|e| anyhow!("JWT encode failed for user {idx}: {e}"))
}
