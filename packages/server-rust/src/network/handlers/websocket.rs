//! WebSocket upgrade handler with inbound/outbound message loops.
//!
//! Uses the socket-split pattern: the WebSocket is split into a sender
//! (owned by the outbound task) and a receiver (owned by the inbound loop).
//! This avoids holding a single mutable reference across concurrent reads
//! and writes.
//!
//! Authentication is two-phase: Phase 1 reads messages sequentially until
//! the connection is authenticated (or the connection closes). Phase 2
//! spawns each dispatch task concurrently, bounded by a semaphore, so the
//! reader can continue consuming frames while previous dispatches are
//! still in flight. If no JWT secret is configured, Phase 1 is skipped.

use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Version};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use futures_util::sink::{Sink, SinkExt};
use futures_util::stream::StreamExt;
use hyper::upgrade::{OnUpgrade, Upgraded};
use hyper_util::rt::TokioIo;
use tokio::sync::{mpsc, oneshot, RwLock, Semaphore};
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::frame::coding::{CloseCode, Data as OpData, OpCode};
use tokio_tungstenite::tungstenite::protocol::frame::Frame;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Role, WebSocketConfig};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;
use tokio_util::sync::CancellationToken;
use topgun_core::messages::base::{OpOrigin, OpOriginFloors};
use topgun_core::messages::hybrid::HybridSearchRespPayload;
use topgun_core::messages::query::{QueryRespMessage, QueryRespPayload};
use topgun_core::messages::search::SearchRespPayload;
use topgun_core::messages::{
    AuthAckData, AuthFailData, ClientOp, DeviceAckData, ErrorPayload, Message as TopGunMessage,
    OpAckMessage, OpAckPayload, WriteConcern,
};
use topgun_core::{hash_to_partition, PARTITION_COUNT};
use tracing::{debug, warn};

use super::auth::{
    AuthHandler, TokenRefusal, AUTH_FAIL_PRINCIPAL_CHANGED, AUTH_FAIL_TOKEN_EXPIRED,
};
use super::decode;
use super::AppState;
use crate::network::config::ConnectionConfig;
use crate::network::connection::{ConnectionHandle, ConnectionId, ConnectionMetadata};
use crate::network::delta_stage::{DeltaStage, RegistrationId};
use crate::network::device_identity::{
    frontier_client_id, guest_credential_key, guest_present_or_mint, DeviceIdentityStore,
};
use crate::network::rate_limit::{
    client_address, CallerKeys, Charge, METRIC_OP_RATE_REFUSALS_TOTAL,
};
use crate::network::{ConnectionKind, OutboundMessage};
use crate::query::delta_buffer::QUERY_SNAPSHOT_OVERFLOW;
use crate::service::classify::OperationService;
use crate::service::dispatch::PartitionDispatcher;
use crate::service::domain::query::{
    acquire_subscribe_slot, count_query_sub_failure, query_sub_failed_frame,
    unreadable_query_frame, UnreadableQuery, SUBSCRIBE_SLOTS_PER_CONNECTION,
};
use crate::service::operation::{
    CallerOrigin, ClassifyError, ErrorDisposition, OpOutcome, OpVerdict, Operation, OperationError,
    OperationResponse, SubscribeSlot, ALL_ERROR_KINDS,
};
use topgun_core::types::PrincipalKind;
use topgun_core::Principal;

/// Maximum number of in-flight dispatch tasks per connection.
///
/// Each spawned task holds a semaphore permit until its dispatch completes.
/// This bounds memory and task overhead: at 6-11µs per op, 32 slots is
/// ~200µs of parallelism — enough to saturate the pipeline without
/// accumulating an unbounded backlog.
const MAX_IN_FLIGHT: u32 = 32;

/// The server side of a client WebSocket connection.
pub(crate) type ServerSocket = WebSocketStream<TokioIo<Upgraded>>;

/// Upgrades an HTTP/1.1 request to a client WebSocket connection, then hands
/// off to `handle_socket` for the message processing loops.
///
/// The upgrade is done here rather than by axum's extractor because axum's
/// socket cannot send continuation frames, and every outbound message larger
/// than one frame needs them (`TG-WS-001`). Its rules are those of axum 0.8's
/// extractor, in the same order and with the same rejection statuses and
/// bodies, so every request gets the answer it got before.
///
/// # Panics
///
/// Never in practice: the accept key is base64, which always converts to a
/// header value.
pub async fn ws_upgrade_handler(State(state): State<AppState>, mut request: Request) -> Response {
    let (key, on_upgrade) = match upgrade_request(&mut request) {
        Ok(parts) => parts,
        Err(rejection) => return rejection.into_response(),
    };
    let chunked = chunk_capability(request.uri().query());
    // The peer address and the forwarding headers exist only on this request;
    // only the client address resolved from them is kept for the connection,
    // and only until its op budget is resolved (`TG-RATE-002`). Optional, so a
    // router served without connect info still upgrades.
    let peer = request
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|info| info.0);
    let client_addr = client_address(peer, request.headers(), state.config.trust_forwarded_for);
    let config = ws_config(&state.config.connection);
    tokio::spawn(async move {
        let upgraded = match on_upgrade.await {
            Ok(upgraded) => upgraded,
            Err(e) => {
                debug!("WebSocket upgrade failed: {e}");
                return;
            }
        };
        let socket =
            WebSocketStream::from_raw_socket(TokioIo::new(upgraded), Role::Server, Some(config))
                .await;
        handle_socket(socket, state, chunked, client_addr).await;
    });

    let mut response = Response::new(Body::empty());
    *response.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
    let headers = response.headers_mut();
    headers.insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
    headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
    // The accept key is base64, which is always a valid header value, so the
    // conversion cannot fail (axum's own handshake expects it the same way).
    headers.insert(
        header::SEC_WEBSOCKET_ACCEPT,
        HeaderValue::try_from(derive_accept_key(key.as_bytes()))
            .expect("a base64 accept key is a valid header value"),
    );
    response
}

/// A refused upgrade: the status and body axum's extractor answers for it.
type UpgradeRejection = (StatusCode, &'static str);

/// Checks an upgrade request and takes its key and upgrade handle.
///
/// Every rule reads only the first value of its header. An offered
/// `Sec-WebSocket-Protocol` or `Sec-WebSocket-Extensions` is neither refused
/// nor echoed: no subprotocol or extension is negotiated.
fn upgrade_request(request: &mut Request) -> Result<(HeaderValue, OnUpgrade), UpgradeRejection> {
    // Above HTTP/1.1 a WebSocket is opened with CONNECT, which the `get`
    // route this handler is mounted on never passes here.
    if request.version() > Version::HTTP_11 {
        return Err((
            StatusCode::METHOD_NOT_ALLOWED,
            "Request method must be `CONNECT`",
        ));
    }
    if request.method() != Method::GET {
        return Err((
            StatusCode::METHOD_NOT_ALLOWED,
            "Request method must be `GET`",
        ));
    }
    let headers = request.headers();
    let connection_names_upgrade = headers
        .get(header::CONNECTION)
        .and_then(|value| std::str::from_utf8(value.as_bytes()).ok())
        .is_some_and(|value| value.to_ascii_lowercase().contains("upgrade"));
    if !connection_names_upgrade {
        return Err((
            StatusCode::BAD_REQUEST,
            "Connection header did not include 'upgrade'",
        ));
    }
    if !header_is(headers, &header::UPGRADE, "websocket") {
        return Err((
            StatusCode::BAD_REQUEST,
            "`Upgrade` header did not include 'websocket'",
        ));
    }
    let key = headers.get(header::SEC_WEBSOCKET_KEY).cloned().ok_or((
        StatusCode::BAD_REQUEST,
        "`Sec-WebSocket-Key` header missing",
    ))?;
    if !header_is(headers, &header::SEC_WEBSOCKET_VERSION, "13") {
        return Err((
            StatusCode::BAD_REQUEST,
            "`Sec-WebSocket-Version` header did not include '13'",
        ));
    }
    let on_upgrade = request.extensions_mut().remove::<OnUpgrade>().ok_or((
        StatusCode::UPGRADE_REQUIRED,
        "WebSocket request couldn't be upgraded since no upgrade state was present",
    ))?;
    Ok((key, on_upgrade))
}

/// Whether the upgrade request opted in to chunked delivery (`TG-WS-002`):
/// its query holds, as one `&`-separated pair, exactly `tg_chunks=1`.
///
/// The client sends the pair literally, so nothing is percent-decoded, and
/// any other value or spelling leaves the connection on whole messages.
fn chunk_capability(query: Option<&str>) -> bool {
    query.is_some_and(|query| query.split('&').any(|pair| pair == "tg_chunks=1"))
}

/// Whether the first value of `name` equals `value`, ignoring ASCII case.
fn header_is(headers: &HeaderMap, name: &HeaderName, value: &str) -> bool {
    headers
        .get(name)
        .is_some_and(|got| got.as_bytes().eq_ignore_ascii_case(value.as_bytes()))
}

/// The transport settings of a client connection: the connection's four
/// limits, every other setting at tungstenite's default.
fn ws_config(connection: &ConnectionConfig) -> WebSocketConfig {
    WebSocketConfig::default()
        .write_buffer_size(connection.ws_write_buffer_size)
        .max_write_buffer_size(connection.ws_max_write_buffer_size)
        // Cap inbound message/frame size so an unauthenticated client cannot force
        // a large allocation (tungstenite defaults are 64 MiB / 16 MiB) and so the
        // depth-checked decoder only ever sees bounded frames.
        .max_message_size(Some(connection.ws_max_message_size))
        .max_frame_size(Some(connection.ws_max_frame_size))
}

/// Processes a connected WebSocket: registers it, runs message loops, and
/// cleans up on disconnect.
///
/// Two-phase message processing:
/// - Phase 1 (auth): reads messages sequentially until authenticated. If no
///   JWT secret is configured the connection skips directly to Phase 2.
/// - Phase 2 (pipeline): each binary frame spawns a concurrent dispatch task
///   bounded by `MAX_IN_FLIGHT` semaphore permits.
///
/// On exit, what the connection holds in the session registries is released
/// without waiting for its requests in flight, and, if there were any, once
/// more after the last of them ended, because a request may enter the
/// connection into a registry until its handler has ended (`TG-WS-005`).
#[allow(clippy::too_many_lines)]
async fn handle_socket(
    mut socket: ServerSocket,
    state: AppState,
    chunked: bool,
    client_addr: Option<std::net::IpAddr>,
) {
    let (handle, rx) = state
        .registry
        .register(ConnectionKind::Client, &state.config.connection);
    let conn_id = handle.id;

    debug!("WebSocket connected: {:?}", conn_id);

    // Register the refusal series at zero before this connection can write
    // anything, so a scrape taken between connect and first write reads an
    // explicit zero rather than an absent series. Cost is one `Once` check per
    // connection and nothing per operation.
    register_client_op_refusal_series();

    // Send AUTH_REQUIRED before splitting the socket, so the client
    // knows to authenticate before sending any other messages.
    if let Some(ref secret) = state.jwt_secret {
        let auth_handler = AuthHandler::new(secret.clone(), state.auth_validator.clone());
        if let Err(e) = auth_handler.send_auth_required(&mut socket).await {
            warn!("failed to send AUTH_REQUIRED to {:?}: {}", conn_id, e);
            release_session_state(&state, conn_id);
            state.registry.remove(conn_id);
            return;
        }
    }

    let (sender, mut receiver) = socket.split();

    // Outbound task owns the write half of the socket and drains the mpsc
    // channel in queue order. Its framing is fixed here for the connection's
    // whole lifetime.
    let framing = OutboundFraming::new(&state.config.connection, chunked);
    #[cfg(test)]
    let sender = writer_fault::FaultSink::new(sender, &handle.stage);
    let outbound_handle = tokio::spawn(outbound_task(
        sender,
        rx,
        framing,
        Arc::clone(&handle.stage),
        handle.cancel.clone(),
    ));

    // Tracks auth state for phase switching. AtomicBool avoids RwLock
    // contention in Phase 2 — set once in Phase 1, read once to decide
    // which phase to enter. handle.metadata is still written during Phase 1
    // so domain services can read the principal.
    let authenticated = AtomicBool::new(false);

    // Semaphore limits in-flight dispatch tasks to MAX_IN_FLIGHT. A task holds
    // its permit until its worker has answered, so all permits free means that
    // no request of this connection can touch a registry any more. A subscribe
    // task outlives the permit of its request and is safe only through its
    // reservation, without which it registers nothing (TG-LIVE-006).
    let semaphore = Arc::new(Semaphore::new(MAX_IN_FLIGHT as usize));

    // The connection's subscribe slots, apart from the dispatch permits above:
    // a `QUERY_SUB` holds one until its subscribe task ends, so one connection
    // waits for its own subscribes instead of taking the node's subscribe-task
    // bound for itself (TG-LIVE-006).
    let subscribe_slots = Arc::new(Semaphore::new(SUBSCRIBE_SLOTS_PER_CONNECTION));

    // Cancellation signal for forced teardown by the reaper. Cloned (cheap —
    // Arc inside) so both read phases can select on it without borrowing the
    // handle across the moves they perform on the disconnect path.
    let cancel = handle.cancel.clone();

    // The `exp` of the token the handshake admitted; `None` on a NO_AUTH server.
    let mut token_exp: Option<u64> = None;

    // Phase 1: sequential auth — only proceed when JWT secret is configured.
    // If no secret is set, every connection is pre-authenticated.
    if state.jwt_secret.is_some() {
        // Bound the auth handshake: a client that connects and never finishes
        // authenticating (slowloris) must not hold a connection slot forever.
        // The deadline is enforced per read; malformed frames `continue` the
        // loop but do not reset it.
        let auth_deadline = tokio::time::Instant::now() + state.config.connection.auth_timeout;
        'auth: loop {
            let next = tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    debug!("connection {:?} reaped during auth phase", conn_id);
                    semaphore.close();
                    drop(handle);
                    join_outbound_with_timeout(outbound_handle, conn_id).await;
                    release_session_state(&state, conn_id);
                    state.registry.remove(conn_id);
                    debug!("WebSocket disconnected: {:?}", conn_id);
                    return;
                }
                () = tokio::time::sleep_until(auth_deadline) => {
                    debug!(
                        "connection {:?} exceeded auth deadline; closing (slowloris guard)",
                        conn_id
                    );
                    semaphore.close();
                    drop(handle);
                    join_outbound_with_timeout(outbound_handle, conn_id).await;
                    release_session_state(&state, conn_id);
                    state.registry.remove(conn_id);
                    debug!("WebSocket disconnected: {:?}", conn_id);
                    return;
                }
                msg = receiver.next() => msg,
            };
            match next {
                Some(Ok(Message::Binary(data))) => {
                    // Depth-checked decode BEFORE auth: our version-independent
                    // guard against an unbounded recursive decode (a deeply-nested
                    // frame), which on a codec without an internal cap would
                    // stack-overflow and abort the whole node from an
                    // unauthenticated client. Over-deep/malformed frames are
                    // dropped, not fatal.
                    let tg_msg = match decode::decode_depth_checked::<TopGunMessage>(&data) {
                        Ok(msg) => msg,
                        Err(e) => {
                            debug!("failed to deserialize message from {:?}: {}", conn_id, e);
                            continue;
                        }
                    };

                    if let TopGunMessage::Auth(ref auth_msg) = tg_msg {
                        if let Some(ref secret) = state.jwt_secret {
                            match AuthHandler::from_state(secret, &state)
                                .handle_auth(
                                    auth_msg,
                                    &handle.tx,
                                    state.config.jwt_clock_skew_secs,
                                    state.config.insecure_forward_auth_errors,
                                )
                                .await
                            {
                                Ok((principal, exp)) => {
                                    token_exp = Some(exp);
                                    // Store principal in metadata so domain services can read it.
                                    // AtomicBool is set after metadata write so no reader sees
                                    // authenticated=true without principal being set.
                                    {
                                        let mut meta = handle.metadata.write().await;
                                        meta.authenticated = true;
                                        meta.principal = Some(principal.clone());
                                    }
                                    authenticated.store(true, Ordering::Release);

                                    // Device identity present-or-mint (fail-open — never blocks
                                    // auth). One-shot here is structural: this arm runs once then
                                    // `break 'auth`s, so there is no second JWT-mode bind site.
                                    let (device_id, device_token) = bind_device_identity(
                                        &state,
                                        &handle,
                                        conn_id,
                                        Some(&principal),
                                        auth_msg.device_token.as_deref(),
                                    )
                                    .await;

                                    // Send AUTH_ACK with userId + any device identity via the
                                    // outbound channel.
                                    let ack_msg = TopGunMessage::AuthAck(AuthAckData {
                                        user_id: Some(principal.id.clone()),
                                        device_id,
                                        device_token,
                                        ..Default::default()
                                    });
                                    if let Ok(bytes) = rmp_serde::to_vec_named(&ack_msg) {
                                        let _ =
                                            handle.tx.send(OutboundMessage::Binary(bytes)).await;
                                    }

                                    debug!(
                                        user_id = %principal.id,
                                        "connection {:?} authenticated",
                                        conn_id
                                    );

                                    break 'auth;
                                }
                                Err(e) => {
                                    // AUTH_FAIL already sent by handle_auth; close connection
                                    debug!("auth failed for {:?}: {}", conn_id, e);
                                    // Drain semaphore and drop before returning
                                    semaphore.close();
                                    drop(handle);
                                    join_outbound_with_timeout(outbound_handle, conn_id).await;
                                    release_session_state(&state, conn_id);
                                    state.registry.remove(conn_id);
                                    debug!("WebSocket disconnected: {:?}", conn_id);
                                    return;
                                }
                            }
                        }
                    } else {
                        // Drop non-AUTH messages from unauthenticated connections
                        debug!(
                            "dropping message from unauthenticated connection {:?}",
                            conn_id
                        );
                    }
                }
                Some(Ok(Message::Close(_))) | None => {
                    debug!("connection {:?} closed during auth phase", conn_id);
                    semaphore.close();
                    drop(handle);
                    join_outbound_with_timeout(outbound_handle, conn_id).await;
                    release_session_state(&state, conn_id);
                    state.registry.remove(conn_id);
                    debug!("WebSocket disconnected: {:?}", conn_id);
                    return;
                }
                Some(Ok(Message::Text(_))) => {
                    warn!(
                        "ignoring text message from connection {:?} -- binary only",
                        conn_id
                    );
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => {
                    // Ping/Pong are answered by tungstenite, which never yields a
                    // raw frame on read.
                }
                Some(Err(e)) => {
                    debug!(
                        "WebSocket error on connection {:?} during auth: {}",
                        conn_id, e
                    );
                    semaphore.close();
                    drop(handle);
                    join_outbound_with_timeout(outbound_handle, conn_id).await;
                    release_session_state(&state, conn_id);
                    state.registry.remove(conn_id);
                    debug!("WebSocket disconnected: {:?}", conn_id);
                    return;
                }
            }
        }
    }

    // Resolve principal once for this connection so the authorization middleware
    // can read ctx.principal without performing a registry lookup per operation.
    // This is done after Phase 1 completes so the metadata is guaranteed to be set.
    // Also mark the handshake complete so the reaper switches this connection
    // from the auth-deadline bound to the idle (heartbeat) bound — true for
    // no-auth connections too, which skip Phase 1 entirely.
    let principal: Option<Principal> = {
        let mut meta = handle.metadata.write().await;
        meta.handshake_complete = true;
        meta.principal.clone()
    };

    // Inbound op-rate budget (data-plane fairness). Aggregate load shedding
    // (MAX_IN_FLIGHT + worker-inbox Overloaded) bounds total work but not a
    // single abusive caller; the budget caps one caller's op rate across all
    // of its connections, so a flood is throttled (429 back-off) without
    // starving others or tearing the connection down (`TG-RATE-002`). Resolved
    // once, from the principal the handshake fixed: a refresh never changes the
    // principal, so it never changes the budget.
    let budget = state
        .op_budgets
        .handle(&CallerKeys::for_caller(principal.as_ref(), client_addr));

    // The connection closes at its token's `exp` plus the leeway unless an
    // in-band refresh moves it (`TG-AUTH-001`). One timer for the connection's
    // life, re-armed by a refresh, so no frame constructs one.
    let leeway = state.config.jwt_clock_skew_secs;
    let deadline_for = |exp: u64| {
        if state.config.close_on_token_expiry {
            expiry_deadline(exp, leeway, tokio::time::Instant::now())
        } else {
            None
        }
    };
    let mut deadline = token_exp.and_then(deadline_for);
    let expiry = tokio::time::sleep_until(deadline.unwrap_or_else(tokio::time::Instant::now));
    tokio::pin!(expiry);

    // Phase 2: pipeline mode — each binary frame is dispatched concurrently.
    // The reader continues immediately after spawning, so multiple frames
    // can be in-flight simultaneously up to MAX_IN_FLIGHT.
    loop {
        // Select on the cancel token too, so the reaper can unblock a reader
        // parked on a half-open socket (no FIN, no client traffic). On cancel
        // we fall through to the shared cleanup below. The expiry arm comes
        // before the receiver: under `biased` an arm after it is not polled
        // while a client keeps frames coming, so a flooding client would
        // outlive its token.
        let next = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                debug!("connection {:?} reaped (idle/half-open)", conn_id);
                break;
            }
            () = &mut expiry, if deadline.is_some() => {
                close_expired(&handle, conn_id);
                break;
            }
            msg = receiver.next() => msg,
        };
        match next {
            Some(Ok(Message::Binary(data))) => {
                let decoded = match decode_message(&data) {
                    Ok(msg) => Ok(msg),
                    Err((e, unreadable)) => {
                        debug!("failed to deserialize message from {:?}: {}", conn_id, e);
                        match unreadable {
                            Some(unreadable) => Err(unreadable),
                            None => continue,
                        }
                    }
                };

                // Device-credential presentation, handled at the websocket layer (both
                // modes). A token-less client (NO_AUTH, or a JWT client before it has a
                // token) sends DEVICE_HELLO as its first frame instead of an empty-token
                // AUTH — the latter collides with JWT validation and a JWT server would
                // AUTH_FAIL + tear the connection down. DEVICE_HELLO is a distinct,
                // non-AUTH frame: a JWT server drops it in Phase 1 (never reaching here),
                // and here we run present-or-mint and reply DEVICE_ACK. It NEVER enters
                // data-plane dispatch. The identity namespace follows the connection's
                // authenticated principal (Some in the unlikely JWT-in-Phase-2 case, None
                // → sentinel in NO_AUTH).
                if let Ok(TopGunMessage::DeviceHello(ref hello)) = decoded {
                    // One-shot binding (explicit Phase-2 guard): once an identity is bound,
                    // drop any further DEVICE_HELLO so in-flight identity-scoped state is
                    // never silently re-attributed. This also makes the handler a safe
                    // no-op for an already-authenticated JWT connection (bound in Phase 1).
                    // The read loop is sequential, so the first bind wins and later frames
                    // observe device_id = Some.
                    let already_bound = handle.metadata.read().await.device_id.is_some();
                    if already_bound {
                        debug!(
                            "dropping repeat DEVICE_HELLO on bound connection {:?}",
                            conn_id
                        );
                        continue;
                    }
                    let (device_id, device_token) = bind_device_identity(
                        &state,
                        &handle,
                        conn_id,
                        principal.as_ref(),
                        hello.device_token.as_deref(),
                    )
                    .await;
                    // Reply DEVICE_ACK only when an identity was actually bound (a store
                    // must be wired); network-only test servers stay identity-less.
                    if device_id.is_some() {
                        let ack = TopGunMessage::DeviceAck(DeviceAckData {
                            device_id,
                            device_token,
                        });
                        if let Ok(bytes) = rmp_serde::to_vec_named(&ack) {
                            let _ = handle.tx.send(OutboundMessage::Binary(bytes)).await;
                        }
                    }
                    continue;
                }

                // Inbound op-rate limit, charged to the budget every connection
                // of this caller shares. Cost = number of ops the frame carries
                // (a batch counts as its op count) so one caller's flood is
                // throttled fairly. On exceed we send a 429 back-off and
                // drop the frame — the connection stays up and recovers as tokens
                // refill (отбой, не падение).
                //
                // A transport envelope is unpacked here, before the charge, and
                // the unpacked value is what the dispatch task is handed: the
                // cost is computed from the very messages that will be
                // dispatched, so the two cannot come to disagree (TG-RATE-001).
                let frame = match decoded {
                    Ok(TopGunMessage::Batch(batch)) => {
                        InboundFrame::Envelope(UnpackedEnvelope::unpack(&batch.data))
                    }
                    Ok(other) => InboundFrame::Message(other),
                    Err(unreadable) => InboundFrame::Unreadable(unreadable),
                };
                let op_cost = frame.cost();
                let sync_request = match &frame {
                    InboundFrame::Message(msg) => SyncRequest::of(msg),
                    _ => None,
                };
                if let Charge::Refused { .. } = budget.charge(op_cost) {
                    metrics::counter!(METRIC_OP_RATE_REFUSALS_TOTAL, "transport" => "ws")
                        .increment(1);
                    debug!(
                        "rate limit exceeded for {:?} (op_cost={}); backing off",
                        conn_id, op_cost
                    );
                    let code = OperationError::Overloaded.wire_code();
                    let message = "rate limit exceeded, slow down".to_string();
                    if let Some(request) = sync_request {
                        // The client waits for an answer to this request and
                        // repeats it only when told of the refusal, so this one
                        // is never dropped (TG-SYNC-006). Reading stops until
                        // the client takes what is queued for it.
                        let refusal = request.failed(code, message);
                        tokio::select! {
                            biased;
                            () = cancel.cancelled() => {
                                debug!("connection {:?} reaped (idle/half-open)", conn_id);
                                break;
                            }
                            () = &mut expiry, if deadline.is_some() => {
                                close_expired(&handle, conn_id);
                                break;
                            }
                            () = send_frame(&refusal, &handle.tx) => {}
                        }
                        continue;
                    }
                    let err_msg = TopGunMessage::Error {
                        payload: ErrorPayload {
                            code,
                            message,
                            details: None,
                        },
                    };
                    if let Ok(bytes) = rmp_serde::to_vec_named(&err_msg) {
                        // Best-effort, non-blocking: a flooding client is by
                        // definition behind on its outbound channel, so awaiting
                        // here would stall this read loop on the very connection
                        // we are throttling (and would gate its own recovery
                        // tokens). If the channel is full, dropping the 429 is
                        // fine — the client is already getting backpressure.
                        let _ = handle.try_send(OutboundMessage::Binary(bytes));
                    }
                    continue;
                }

                // In-band refresh (`TG-AUTH-001`). Only a server with a secret
                // verifies tokens; on a NO_AUTH server the frame goes on to
                // dispatch, which drops it without a reply, as it always did. An
                // AUTH inside a BATCH envelope is not a `Message` frame and is
                // refused by dispatch the same way.
                if let (InboundFrame::Message(TopGunMessage::Auth(auth_msg)), Some(secret)) =
                    (&frame, state.jwt_secret.as_deref())
                {
                    let verified = AuthHandler::from_state(secret, &state)
                        .verify_token_with_expiry(&auth_msg.token, leeway)
                        .await;
                    match refresh_principal(&handle, verified).await {
                        Ok(exp) => {
                            deadline = deadline_for(exp);
                            if let Some(at) = deadline {
                                expiry.as_mut().reset(at);
                            }
                        }
                        Err((code, reason)) => {
                            warn!(reason = %reason, "in-band token refresh refused; closing {:?}", conn_id);
                            let error = if state.config.insecure_forward_auth_errors {
                                reason
                            } else {
                                "Authentication failed".to_string()
                            };
                            refuse_and_close(&handle, code, error, "token refused");
                            break;
                        }
                    }
                    continue;
                }

                // Confirmed-apply ACK: advance the per-device causal frontier inline.
                // Identity-scoped and connection-ownership-fenced, so it is handled here
                // (it needs the connection's device identity + the ownership registry,
                // both in `state`/`handle`) rather than in the spawned data-plane
                // dispatch task. The read loop is sequential, so cursor monotonicity is
                // naturally preserved across a connection's ACK stream.
                if let InboundFrame::Message(TopGunMessage::ClientApplyAck(ref ack)) = frame {
                    handle_client_apply_ack(
                        &state,
                        &handle,
                        conn_id,
                        principal.as_ref(),
                        ack.cursor,
                    )
                    .await;
                    continue;
                }

                // Acquire a permit before spawning. With every permit in use the
                // wait lasts until one of the requests in flight ends, so it
                // watches what ends the connection meanwhile; a frame read but
                // not dispatched then is dropped like the ones not yet read.
                let permit = tokio::select! {
                    biased;
                    () = cancel.cancelled() => {
                        debug!("connection {:?} reaped (idle/half-open)", conn_id);
                        break;
                    }
                    () = &mut expiry, if deadline.is_some() => {
                        close_expired(&handle, conn_id);
                        break;
                    }
                    permit = semaphore.clone().acquire_owned() => permit,
                };
                // Nothing closes the semaphore while this loop runs, so the
                // `else` is never taken.
                let Ok(permit) = permit else {
                    break;
                };

                // No later frame is read until every `QUERY_SUB` of this one
                // holds a subscribe slot and every subscribe and unsubscribe
                // of a query or a search in it is in the global worker's inbox
                // (or was refused there). The worker runs its inbox in order,
                // so a connection's subscribes and unsubscribes take effect in
                // the order the client sent them (TG-LIVE-006).
                let query_messages = frame.query_messages();
                let (subscribes, admitted) = if query_messages == 0 {
                    (None, None)
                } else {
                    let (done, admitted) = oneshot::channel();
                    let subscribes = FrameSubscribes {
                        slots: subscribe_slots.clone(),
                        remaining: query_messages,
                        done: Some(done),
                    };
                    (Some(subscribes), Some(admitted))
                };

                let conn = FrameConnection::of(&handle);
                let op_service = state.operation_service.clone();
                let dispatcher = state.dispatcher.clone();
                let principal_clone = principal.clone();

                tokio::spawn(async move {
                    dispatch_message(
                        frame,
                        conn,
                        principal_clone,
                        op_service,
                        dispatcher,
                        subscribes,
                    )
                    .await;
                    drop(permit); // Release after dispatch completes
                });

                // A sent value and a dropped sender both end the wait.
                if let Some(admitted) = admitted {
                    tokio::select! {
                        biased;
                        () = cancel.cancelled() => {
                            debug!("connection {:?} reaped (idle/half-open)", conn_id);
                            break;
                        }
                        () = &mut expiry, if deadline.is_some() => {
                            close_expired(&handle, conn_id);
                            break;
                        }
                        _ = admitted => {}
                    }
                }
            }
            Some(Ok(Message::Close(_))) | None => {
                debug!("close frame received from connection {:?}", conn_id);
                break;
            }
            Some(Ok(Message::Text(_))) => {
                // TopGun uses binary MsgPack only; text messages are unexpected.
                warn!(
                    "ignoring text message from connection {:?} -- binary only",
                    conn_id
                );
            }
            Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => {
                // Ping/Pong are answered by tungstenite, which never yields a
                // raw frame on read.
            }
            Some(Err(e)) => {
                debug!("WebSocket error on connection {:?}: {}", conn_id, e);
                break;
            }
        }
    }

    // The connection is ending: its subscribe tasks stop now, before the wait
    // below, rather than scanning for a client that is gone (TG-LIVE-006).
    cancel.cancel();

    drop(handle);

    // Wait for the outbound task to finish flushing, then abort it if it is
    // wedged so a stuck writer cannot linger holding the socket. This comes
    // before any wait for the requests in flight: one of them may be parked on
    // the full outbound queue, which only the end of the writer frees.
    join_outbound_with_timeout(outbound_handle, conn_id).await;

    // Another client may be waiting for a lock of this connection, and a
    // request in flight can take as long as its worker's inbox and its handler
    // take, so what is held now is released without waiting for the requests.
    let none_in_flight = semaphore.try_acquire_many(MAX_IN_FLIGHT).is_ok();
    release_session_state(&state, conn_id);
    state.registry.remove(conn_id);
    debug!("WebSocket disconnected: {:?}", conn_id);

    if !none_in_flight {
        // The read half keeps the TCP connection open.
        drop(receiver);
        // A request that ran after the release above entered a dead connection
        // into a registry, and nothing else would take it out (`TG-WS-005`).
        // The wait has no time limit, because a request that outlived the limit
        // would leave its entry for good. A request that never ends keeps this
        // task waiting, and what the connection held before is free already.
        let _all = semaphore.acquire_many(MAX_IN_FLIGHT).await;
        release_session_state(&state, conn_id);
        state.registry.remove(conn_id);
    }
}

/// The counter of connections closed because their token expired.
const TOKEN_EXPIRY_CLOSES_TOTAL: &str = "topgun_ws_token_expiry_closes_total";

/// Describes `topgun_ws_token_expiry_closes_total` and registers it at zero, so
/// the first scrape reads an explicit zero. The binary calls it once after the
/// recorder is installed; for an embedder that does not, the series appears on
/// the first close.
pub fn register_token_expiry_metrics() {
    metrics::describe_counter!(
        TOKEN_EXPIRY_CLOSES_TOTAL,
        "Client WebSocket connections closed because their token's exp plus the leeway passed"
    );
    metrics::counter!(TOKEN_EXPIRY_CLOSES_TOTAL).increment(0);
}

/// When a connection admitted by a token with `exp` closes: `exp + leeway` on
/// the wall clock, carried onto the monotonic clock from `now`. A deadline
/// already passed is `now`. `None` when the sum overflows or does not fit the
/// timer, so an absurd `exp` leaves the connection without a deadline rather
/// than panicking. A wall-clock step after this call is not followed.
fn expiry_deadline(
    exp: u64,
    leeway: u64,
    now: tokio::time::Instant,
) -> Option<tokio::time::Instant> {
    let closes_at = std::time::Duration::from_secs(exp.checked_add(leeway)?);
    let since_epoch = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    now.checked_add(closes_at.saturating_sub(since_epoch))
}

/// Decides an in-band `AUTH` against the connection's stored principal
/// (`TG-AUTH-001`): the new token's `exp` when it verified and names the same
/// tenant, id, kind and set of roles; otherwise the `AUTH_FAIL` code (4401
/// expired, 4409 another principal, none for any other refusal) and the reason.
/// An accepted refresh is acknowledged here with `AUTH_ACK`, naming the bound
/// device; a presented device token is ignored, so a refresh never re-binds.
/// The stored principal is never replaced: a refresh extends a connection, it
/// never changes who it is.
async fn refresh_principal(
    handle: &ConnectionHandle,
    verified: Result<(Principal, u64), TokenRefusal>,
) -> Result<u64, (Option<u32>, String)> {
    fn roles(p: &Principal) -> std::collections::BTreeSet<&str> {
        p.roles.iter().map(String::as_str).collect()
    }
    let (presented, exp) = verified.map_err(|refusal| {
        (
            refusal.expired.then_some(AUTH_FAIL_TOKEN_EXPIRED),
            refusal.reason,
        )
    })?;
    let meta = handle.metadata.read().await;
    let same = meta.principal.as_ref().is_some_and(|current| {
        current.tenant == presented.tenant
            && current.id == presented.id
            && current.kind == presented.kind
            && roles(current) == roles(&presented)
    });
    if same {
        let ack = TopGunMessage::AuthAck(AuthAckData {
            user_id: Some(presented.id),
            device_id: meta.device_id.clone(),
            ..Default::default()
        });
        if let Ok(bytes) = rmp_serde::to_vec_named(&ack) {
            // Never waits: a read loop parked on a client that does not read
            // would not poll the expiry, and the connection would outlive the
            // token. A full channel drops the ack.
            let _ = handle.try_send(OutboundMessage::Binary(bytes));
        }
        Ok(exp)
    } else {
        Err((
            Some(AUTH_FAIL_PRINCIPAL_CHANGED),
            "the token names another principal than the connection's".to_string(),
        ))
    }
}

/// Closes a connection whose token has expired (`TG-AUTH-001`).
fn close_expired(handle: &ConnectionHandle, conn_id: ConnectionId) {
    debug!("connection {:?} closed: its token expired", conn_id);
    refuse_and_close(
        handle,
        Some(AUTH_FAIL_TOKEN_EXPIRED),
        "token expired".to_string(),
        "token expired",
    );
    metrics::counter!(TOKEN_EXPIRY_CLOSES_TOTAL).increment(1);
}

/// Queues `AUTH_FAIL` and then a Close frame without waiting, as the reaper
/// does, so the writer sends both and closes the socket at once; without the
/// Close the socket would go only at the teardown's two-second abort, because
/// the registry still holds a sender. A full outbound channel drops them, and
/// the client sees the socket close without them.
fn refuse_and_close(handle: &ConnectionHandle, code: Option<u32>, error: String, reason: &str) {
    let fail = TopGunMessage::AuthFail(AuthFailData {
        error: Some(error),
        code,
    });
    if let Ok(bytes) = rmp_serde::to_vec_named(&fail) {
        let _ = handle.try_send(OutboundMessage::Binary(bytes));
    }
    let _ = handle.try_send(OutboundMessage::Close(Some(reason.to_string())));
}

/// Runs device-credential present-or-mint and binds the resulting identity to the
/// connection (one-shot `device_id`) plus connection ownership (TAKEOVER).
///
/// Returns `(device_id, minted_token)` for the `AUTH_ACK`. **Fail-open:** a missing
/// store or any storage error leaves the connection identity-less (`device_id` stays
/// `None`) and NEVER blocks authentication — an attacker can always claim "no token"
/// anyway, so failing an honest user out buys no security.
///
/// `principal` is `Some` in JWT mode and `None` in `NO_AUTH` mode (keyed under the
/// frontier sentinel namespace). The caller guarantees the one-shot precondition
/// (JWT: structural single Phase-1 bind; `NO_AUTH`: explicit pre-call guard), so this
/// only sets `device_id` when it is still `None`.
async fn bind_device_identity(
    state: &AppState,
    handle: &Arc<ConnectionHandle>,
    conn_id: ConnectionId,
    principal: Option<&Principal>,
    presented: Option<&str>,
) -> (Option<String>, Option<String>) {
    let Some(factory) = state.store_factory.as_ref() else {
        return (None, None);
    };
    let principal_id = principal.map(|p| p.id.as_str());
    let bound = match principal {
        // A guest's credential is checked against the process key and never reaches
        // the store, so guests leave no credential row (`TG-AUTH-002`).
        Some(p) if p.kind == PrincipalKind::Guest => {
            Ok(guest_present_or_mint(guest_credential_key(), p, presented))
        }
        // present_or_mint tags the no-auth namespace structurally from the `None`
        // principal; no content sentinel is substituted here (a JWT `sub` can never
        // forge the tag).
        _ => {
            DeviceIdentityStore::new(factory.data_store())
                .present_or_mint(principal_id, presented)
                .await
        }
    };
    match bound {
        Ok(binding) => {
            {
                let mut meta = handle.metadata.write().await;
                if meta.device_id.is_none() {
                    meta.device_id = Some(binding.device_id.clone());
                }
            }
            // TAKEOVER: a valid credential for an already-owned identity displaces the
            // prior connection, which is closed so its in-flight identity-scoped
            // actions can be fenced out by `is_current_owner`.
            let identity_key = frontier_client_id(principal_id, &binding.device_id);
            if let Some(displaced) = state
                .registry
                .claim_device_ownership(identity_key.clone(), conn_id)
            {
                if let Some(old) = state.registry.get(displaced) {
                    old.cancel();
                }
                warn!(
                    "device-identity takeover on {:?}: displaced {:?}",
                    conn_id, displaced
                );
            }
            // Rehydrate any persisted confirmed-apply cursor for this KNOWN identity
            // into the in-memory frontier BEFORE any ACK, so a reconnecting device pins
            // the prune low-water-mark at its true cursor instead of falling through the
            // "unknown == forgotten" path (which pins nothing and would let the LWM jump
            // forward). A freshly-minted identity has no persisted cursor and correctly
            // stays untracked (unknown → gated). Best-effort: no store → no-op.
            if let Some(frontier) = state.frontier.as_ref() {
                frontier.rehydrate(&identity_key).await;
            }
            (Some(binding.device_id), binding.minted_token)
        }
        Err(e) => {
            debug!(
                "device present-or-mint failed for {:?}: {} (fail-open, identity-less)",
                conn_id, e
            );
            (None, None)
        }
    }
}

/// Handles a client→server confirmed-apply ACK: advances the per-device causal
/// frontier under the bounded, monotone, connection-ownership-fenced rule.
///
/// The replica identity is derived ENTIRELY from server-authenticated connection
/// state — the authenticated `principal` plus the server-issued `device_id` — never
/// from the wire (the ACK carries only `cursor`). The ACK is accepted ONLY from the
/// connection that currently OWNS the identity (342i `is_current_owner` fencing), so
/// a displaced (taken-over) connection's in-flight stale ACK cannot advance the
/// shared cursor past the current owner's durable state. Identity-less connections
/// and rejected stale ACKs are dropped at `debug` (not errors) — they pin nothing.
async fn handle_client_apply_ack(
    state: &AppState,
    handle: &Arc<ConnectionHandle>,
    conn_id: ConnectionId,
    principal: Option<&Principal>,
    claimed: u64,
) {
    let Some(frontier) = state.frontier.as_ref() else {
        return; // frontier not wired (network-only tests) — ACK is a no-op
    };
    let device_id = { handle.metadata.read().await.device_id.clone() };
    let Some(device_id) = device_id else {
        debug!(
            "dropping confirmed-apply ACK from identity-less {:?}",
            conn_id
        );
        return;
    };
    let client = frontier_client_id(principal.map(|p| p.id.as_str()), &device_id);
    if !state.registry.is_current_owner(&client, conn_id) {
        debug!(
            "rejecting stale confirmed-apply ACK from non-owner {:?}",
            conn_id
        );
        return;
    }
    if frontier.confirm_apply_ack(&client, claimed, conn_id).await {
        debug!(conn = ?conn_id, cursor = claimed, "confirmed-apply cursor advanced");
    }
}

/// Releases all session-scoped registry state for a disconnecting connection.
///
/// Invoked at every exit point in `handle_socket` BEFORE `registry.remove(conn_id)`
/// to ensure lock/topic/counter resources are freed even if the connection
/// closes without explicit release messages from the client.
///
/// Each registry field is `Option<Arc<_>>` — `None` is the in-test default
/// so this function is a no-op in test contexts that do not wire the registries.
/// Order: Lock -> Topic -> Counter -> Query -> Journal -> Search -> Hybrid
/// (mirrors the struct field declaration order).
fn release_session_state(state: &AppState, conn_id: ConnectionId) {
    if let Some(ref reg) = state.lock_registry {
        reg.release_on_disconnect(conn_id);
    }
    if let Some(ref reg) = state.topic_registry {
        reg.release_on_disconnect(conn_id);
    }
    if let Some(ref reg) = state.counter_registry {
        reg.release_on_disconnect(conn_id);
    }
    if let Some(ref reg) = state.query_registry {
        reg.unregister_by_connection(conn_id);
    }
    if let Some(ref reg) = state.journal_store {
        reg.unsubscribe_by_connection(conn_id);
    }
    // Removed-id vectors are intentionally dropped: disconnect cleanup needs no
    // downstream fan-out, only the registry-side removal.
    if let Some(ref reg) = state.search_registry {
        let _ = reg.unregister_by_connection(conn_id);
    }
    if let Some(ref reg) = state.hybrid_search_registry {
        let _ = reg.unregister_by_connection(conn_id);
    }
    // Drop this connection's per-connection `delivered` clamp state; the per-identity
    // cursors are untouched (they survive reconnect via rehydration).
    if let Some(ref frontier) = state.frontier {
        frontier.remove_connection(conn_id);
    }
}

/// Hard upper bound on the number of inner items a single transport `Batch`
/// frame may carry.
///
/// Bounds worst-case per-frame work: the 2 MB inbound frame cap lets a
/// `Batch.data` blob pack roughly 524K minimal 4-byte length-prefixed entries,
/// each of which would otherwise drive a decode + classify + dispatch. Capping
/// at `8_192` keeps per-frame cost bounded while sitting far above any
/// legitimate batch size (tens to low thousands), so honest clients never hit it.
/// The cap is checked on the framing alone, before any inner item is decoded.
const MAX_BATCH_INNER_ITEMS: usize = 8_192;

/// Counts the well-formed length-prefixed inner items packed into a transport
/// `Batch.data` blob, without decoding any inner payload.
///
/// The framing rule is the one [`UnpackedEnvelope::unpack`] walks by: read a
/// 4-byte big-endian length prefix, skip that many bytes, repeat. A truncated
/// trailing prefix or payload ends the walk. Its one caller is that
/// constructor, which uses the count to decide whether the envelope may be
/// decoded at all.
///
/// Comparisons are written against the remaining byte count (`data.len() -
/// offset`) rather than `offset + len` so an adversarial length prefix near
/// `u32::MAX` cannot overflow `usize` on a 32-bit target (where it would
/// otherwise wrap the truncation guard and spin the walk). `offset <= data.len()`
/// holds on every iteration, so the subtraction never underflows.
///
/// Pure pointer arithmetic over the already-in-memory slice: no heap allocation,
/// no inner decode.
fn count_batch_items(data: &[u8]) -> usize {
    let mut offset = 0;
    let mut count = 0;
    while data.len() - offset >= 4 {
        let len = u32::from_be_bytes([
            data[offset],
            data[offset + 1],
            data[offset + 2],
            data[offset + 3],
        ]) as usize;
        offset += 4;
        if len > data.len() - offset {
            // Truncated payload: the unpacker stops here, so do we.
            break;
        }
        offset += len;
        count += 1;
    }
    count
}

/// What a `QUERY_SUB` or a search that does not decode still says.
#[derive(serde::Deserialize)]
struct UnreadableFrame {
    #[serde(rename = "type")]
    kind: String,
    payload: UnreadablePayload,
}

/// The ids a payload may carry, of any type: the kind says which one counts.
#[derive(serde::Deserialize)]
struct UnreadablePayload {
    #[serde(rename = "queryId")]
    query: Option<rmpv::Value>,
    #[serde(rename = "requestId")]
    request: Option<rmpv::Value>,
    #[serde(rename = "subscriptionId")]
    subscription: Option<rmpv::Value>,
}

/// A request this server cannot read, by the id its error answer carries.
#[derive(Debug)]
enum Unreadable {
    Query(String),
    Search(SearchId),
}

impl Unreadable {
    /// `None` for a frame of another kind, or without the id of its kind.
    fn of(frame: &UnreadableFrame) -> Option<Self> {
        let payload = &frame.payload;
        let text = |id: &Option<rmpv::Value>| Some(id.as_ref()?.as_str()?.to_string());
        Some(match frame.kind.as_str() {
            "QUERY_SUB" => Self::Query(text(&payload.query)?),
            "SEARCH" => Self::Search(SearchId::Text(text(&payload.request)?)),
            "SEARCH_SUB" => Self::Search(SearchId::Text(text(&payload.subscription)?)),
            "HYBRID_SEARCH" => Self::Search(SearchId::Hybrid(text(&payload.request)?)),
            "HYBRID_SEARCH_SUB" => Self::Search(SearchId::Hybrid(text(&payload.subscription)?)),
            _ => return None,
        })
    }

    /// The one answer to it, whose text holds nothing of the request
    /// (TG-LIVE-006, TG-SRCH-001).
    fn answer(self) -> TopGunMessage {
        match self {
            Self::Query(query_id) => unreadable_query_frame(&query_id, UnreadableQuery::Frame),
            Self::Search(id) => {
                id.failed("the search could not be read by this server".to_string())
            }
        }
    }
}

/// The request or subscription id of a search, which its answer carries.
#[derive(Debug)]
enum SearchId {
    Text(String),
    Hybrid(String),
}

impl SearchId {
    /// The id of `msg`, if it is one of the four searches that are answered.
    fn of(msg: &TopGunMessage) -> Option<Self> {
        Some(match msg {
            TopGunMessage::Search { payload } => Self::Text(payload.request_id.clone()),
            TopGunMessage::SearchSub { payload } => Self::Text(payload.subscription_id.clone()),
            TopGunMessage::HybridSearch { payload } => Self::Hybrid(payload.request_id.clone()),
            TopGunMessage::HybridSearchSub { payload } => {
                Self::Hybrid(payload.subscription_id.clone())
            }
            _ => return None,
        })
    }

    /// The error answer of this search; `error` is a text of the server's own,
    /// never an error's message, which may name a map, a tenant or an internal
    /// detail (TG-SRCH-001).
    fn failed(self, error: String) -> TopGunMessage {
        match self {
            Self::Text(request_id) => TopGunMessage::SearchResp {
                payload: SearchRespPayload {
                    request_id,
                    results: Vec::new(),
                    total_count: 0,
                    error: Some(error),
                },
            },
            Self::Hybrid(request_id) => TopGunMessage::HybridSearchResp {
                payload: HybridSearchRespPayload {
                    request_id,
                    results: Vec::new(),
                    search_time_ms: 0,
                    error: Some(error),
                },
            },
        }
    }
}

/// Decodes one message. With the error comes what a `QUERY_SUB` or a search
/// that is well formed but holds something this server does not know, such as
/// an operator, is to be answered under: dropped without an answer, its caller
/// would wait for ever (TG-LIVE-006, TG-SRCH-001). A frame refused for its depth
/// or as malformed is not read again.
fn decode_message(data: &[u8]) -> Result<TopGunMessage, (decode::DecodeError, Option<Unreadable>)> {
    decode::decode_depth_checked(data).map_err(|e| {
        let unreadable = match e {
            decode::DecodeError::Decode(_) => {
                decode::decode_depth_checked::<UnreadableFrame>(data).ok()
            }
            decode::DecodeError::TooDeep | decode::DecodeError::Malformed => None,
        }
        .and_then(|frame| Unreadable::of(&frame));
        (e, unreadable)
    })
}

/// Cost, in op-rate-limiter tokens, of one message.
///
/// An `OpBatch` costs the number of operations plus the number of decoded
/// `opOriginFloors` entries it carries, so a peer cannot lower its cost by
/// packing many operations into one message. A floors entry is charged like an
/// operation, whether or not the connection has a principal, because on one
/// that has a principal each entry inserts replay evidence like an applied op,
/// so what one subject displaces of others' evidence stays within its budget
/// (TG-RATE-001, TG-SYNC-005 (i)). Every other
/// message costs one token — a transport `Batch` included: one found inside an
/// envelope is refused at classification and dispatches nothing, and a
/// top-level one is costed by [`UnpackedEnvelope::cost`], not here. Always at
/// least 1, so an empty batch still consumes a token and cannot be used to spin.
fn message_cost(msg: &TopGunMessage) -> u32 {
    let count = match msg {
        TopGunMessage::OpBatch(b) => b.payload.ops.len().saturating_add(
            b.payload
                .op_origin_floors
                .as_ref()
                .map_or(0, OpOriginFloors::len),
        ),
        _ => 1,
    };
    u32::try_from(count.max(1)).unwrap_or(u32::MAX)
}

/// A transport `BATCH` envelope, unpacked once.
///
/// The read loop builds this value before it charges the connection's rate
/// limiter and then moves it into the dispatch task. The cost presented to the
/// limiter and the messages dispatched therefore come from one decode of one
/// value: there is no second walk over the envelope's bytes that could count a
/// different list than the one dispatched (TG-RATE-001).
enum UnpackedEnvelope {
    /// The envelope frames more than [`MAX_BATCH_INNER_ITEMS`] items. None of
    /// them was decoded; the whole frame is answered with one 413.
    OverCap {
        /// Complete framed items in the envelope.
        framed_items: usize,
    },
    /// The envelope's inner items, decoded.
    Unpacked {
        /// Every inner item that decoded, in envelope order, and among them
        /// each `QUERY_SUB` and search that did not, which dispatch answers.
        messages: Vec<Result<TopGunMessage, Unreadable>>,
        /// Framed items that did not decode and get no answer. They are skipped by dispatch and
        /// still paid for, so garbage is never cheaper than a message.
        undecodable: usize,
    },
}

impl UnpackedEnvelope {
    /// Unpacks an envelope's `data`: length-prefixed inner messages, each
    /// preceded by a 4-byte big-endian length.
    ///
    /// This is the only place an envelope's framing is walked with a decode and
    /// the only place an inner item is decoded. It is handed the bytes and
    /// nothing else — in particular not the count the envelope declares, which
    /// the peer controls and which therefore cannot enter the cost.
    ///
    /// A truncated trailing prefix or payload ends the walk. An item that does
    /// not decode is skipped and counted.
    fn unpack(data: &[u8]) -> Self {
        // The cap comes first and reads the framing only, so an over-long
        // envelope costs the server no inner decode at all.
        let framed_items = count_batch_items(data);
        if framed_items > MAX_BATCH_INNER_ITEMS {
            return Self::OverCap { framed_items };
        }

        let mut messages = Vec::with_capacity(framed_items);
        let mut undecodable = 0;
        let mut offset = 0;

        // Comparisons use the remaining byte count (`data.len() - offset`)
        // rather than `offset + len` so an adversarial near-`u32::MAX` length
        // cannot overflow `usize` on a 32-bit target; `offset <= data.len()`
        // holds throughout, so the subtraction never underflows.
        while data.len() - offset >= 4 {
            let len = u32::from_be_bytes([
                data[offset],
                data[offset + 1],
                data[offset + 2],
                data[offset + 3],
            ]) as usize;
            offset += 4;

            if len > data.len() - offset {
                debug!(
                    "truncated batch message (need {} bytes, {} available)",
                    len,
                    data.len() - offset
                );
                break;
            }

            let msg_bytes = &data[offset..offset + len];
            offset += len;

            // Inner messages live inside the batch's opaque `bin` body, which
            // the outer frame's depth pre-scan skips without descending — so
            // each inner message gets its own depth-checked decode, consistent
            // with the top-level Phase 1/2 sites. This is the
            // version-independent guard against an unbounded recursive decode
            // of a deeply-nested inner frame; the pinned rmp_serde also caps
            // recursion at 1024, but that is an unstable codec internal we do
            // not rely on.
            match decode_message(msg_bytes) {
                Ok(msg) => messages.push(Ok(msg)),
                Err((e, unreadable)) => {
                    debug!("failed to deserialize batch inner message: {}", e);
                    match unreadable {
                        Some(unreadable) => messages.push(Err(unreadable)),
                        None => undecodable += 1,
                    }
                }
            }
        }

        Self::Unpacked {
            messages,
            undecodable,
        }
    }

    /// Cost, in op-rate-limiter tokens, of the envelope.
    ///
    /// Computed from what the value holds; there is no stored figure a caller
    /// could set. An unpacked envelope costs what its messages would cost sent
    /// on their own, plus one token per item that did not decode, and at least
    /// one token. An over-cap envelope, of which nothing is dispatched, costs
    /// its framed item count.
    fn cost(&self) -> u32 {
        match self {
            Self::OverCap { framed_items } => u32::try_from(*framed_items).unwrap_or(u32::MAX),
            Self::Unpacked {
                messages,
                undecodable,
            } => messages
                .iter()
                .map(|item| item.as_ref().map_or(1, message_cost))
                .fold(u32::try_from(*undecodable).unwrap_or(u32::MAX), |sum, c| {
                    sum.saturating_add(c)
                })
                .max(1),
        }
    }
}

/// One inbound frame as the read loop hands it to dispatch: a transport
/// envelope already unpacked, or any other message as decoded.
///
/// The message variant is the large one and by far the common one. It is held
/// inline on purpose: the value is built once per frame and moved straight into
/// the dispatch task, and boxing it would cost every frame a heap allocation to
/// make the rare envelope smaller.
#[allow(clippy::large_enum_variant)]
enum InboundFrame {
    Envelope(UnpackedEnvelope),
    Message(TopGunMessage),
    /// A `QUERY_SUB` or a search this server cannot read, to be answered.
    Unreadable(Unreadable),
}

impl InboundFrame {
    /// Cost of the frame, in op-rate-limiter tokens: the number of client
    /// operations it carries, whichever way it packs them.
    fn cost(&self) -> u32 {
        match self {
            Self::Envelope(envelope) => envelope.cost(),
            Self::Message(msg) => message_cost(msg),
            Self::Unreadable(_) => 1,
        }
    }

    /// The subscribes and unsubscribes of queries and searches the frame
    /// carries: the read loop reads no later frame until each is enqueued or
    /// refused. Only a `QUERY_SUB` takes a subscribe slot. An over-long envelope
    /// dispatches nothing.
    fn query_messages(&self) -> usize {
        match self {
            Self::Envelope(UnpackedEnvelope::Unpacked { messages, .. }) => messages
                .iter()
                .flatten()
                .filter(|msg| is_counted_query_message(msg))
                .count(),
            Self::Envelope(UnpackedEnvelope::OverCap { .. }) | Self::Unreadable(_) => 0,
            Self::Message(msg) => usize::from(is_counted_query_message(msg)),
        }
    }
}

/// Whether the read loop waits for `msg` to be enqueued before it reads the
/// next frame: the global worker then runs a connection's subscribes and
/// unsubscribes of queries, searches and hybrid searches in frame order, so an
/// unsubscribe never overtakes its subscribe (TG-LIVE-006).
fn is_counted_query_message(msg: &TopGunMessage) -> bool {
    matches!(
        msg,
        TopGunMessage::QuerySub(_)
            | TopGunMessage::QueryUnsub(_)
            | TopGunMessage::SearchSub { .. }
            | TopGunMessage::SearchUnsub { .. }
            | TopGunMessage::HybridSearchSub { .. }
            | TopGunMessage::HybridSearchUnsub { .. }
    )
}

/// The admission of one frame that carries a counted message
/// ([`is_counted_query_message`]): each of its `QUERY_SUB`s takes one of the
/// connection's subscribe slots (any other counted message takes none and never
/// waits for one), and the read loop, waiting on `done`, reads the next frame
/// once the last of them is enqueued or refused (TG-LIVE-006).
struct FrameSubscribes {
    /// The connection's subscribe slots.
    slots: Arc<Semaphore>,
    /// The frame's counted messages not yet enqueued or refused.
    remaining: usize,
    /// Dropped once `remaining` reaches zero, which wakes the read loop.
    /// `None` signals no one.
    done: Option<oneshot::Sender<()>>,
}

impl FrameSubscribes {
    /// Counts one of the frame's counted messages as handed on.
    fn handed_on(&mut self) {
        self.remaining = self.remaining.saturating_sub(1);
        if self.remaining == 0 {
            self.done = None;
        }
    }
}

/// The connection a frame came in on, as the dispatch of the frame needs it.
struct FrameConnection {
    id: ConnectionId,
    /// Where the answers go.
    tx: mpsc::Sender<OutboundMessage>,
    /// A wait for a subscribe slot or a sync turn ends when it is cancelled.
    cancel: CancellationToken,
    metadata: Arc<RwLock<ConnectionMetadata>>,
}

impl FrameConnection {
    fn of(handle: &ConnectionHandle) -> Self {
        Self {
            id: handle.id,
            tx: handle.tx.clone(),
            cancel: handle.cancel.clone(),
            metadata: Arc::clone(&handle.metadata),
        }
    }

    /// A connection that is in no registry.
    #[cfg(test)]
    fn test(id: ConnectionId, tx: &mpsc::Sender<OutboundMessage>) -> Self {
        Self {
            id,
            tx: tx.clone(),
            cancel: CancellationToken::new(),
            metadata: Arc::default(),
        }
    }
}

/// A request of a map's sync walk, as the `ERROR` that answers its failure
/// names it: the client repeats it, or gives it up, by this name (TG-SYNC-006).
#[derive(Debug)]
struct SyncRequest {
    /// The request's `type` on the wire.
    kind: &'static str,
    map_name: String,
    /// The path of a bucket request.
    path: Option<String>,
}

impl SyncRequest {
    fn of(msg: &TopGunMessage) -> Option<Self> {
        let (kind, map_name, path) = match msg {
            TopGunMessage::SyncInit(init) => ("SYNC_INIT", &init.map_name, None),
            TopGunMessage::ORMapSyncInit(init) => ("ORMAP_SYNC_INIT", &init.map_name, None),
            TopGunMessage::MerkleReqBucket(req) => (
                "MERKLE_REQ_BUCKET",
                &req.payload.map_name,
                Some(&req.payload.path),
            ),
            TopGunMessage::ORMapMerkleReqBucket(req) => (
                "ORMAP_MERKLE_REQ_BUCKET",
                &req.payload.map_name,
                Some(&req.payload.path),
            ),
            _ => return None,
        };
        Some(Self {
            kind,
            map_name: map_name.clone(),
            path: path.cloned(),
        })
    }

    /// The `ERROR` that answers this request.
    fn failed(self, code: u32, message: String) -> TopGunMessage {
        let mut details = vec![
            ("type".into(), self.kind.into()),
            ("mapName".into(), self.map_name.into()),
        ];
        details.extend(self.path.map(|path| ("path".into(), path.into())));
        TopGunMessage::Error {
            payload: ErrorPayload {
                code,
                message,
                details: Some(rmpv::Value::Map(details)),
            },
        }
    }
}

/// Dispatches one deserialized frame through the operation pipeline.
///
/// Takes owned Arc and Sender so this function can be moved into a
/// `tokio::spawn` closure (satisfying the `'static` bound). Helpers called
/// from within this function borrow from its owned locals.
///
/// The inner messages of a `BATCH` envelope are handed on one after another;
/// any other message is handed on as it is. Both go to `dispatch_one_message`,
/// which routes a message and answers it.
async fn dispatch_message(
    frame: InboundFrame,
    conn: FrameConnection,
    principal: Option<Principal>,
    operation_service: Option<Arc<OperationService>>,
    dispatcher: Option<Arc<PartitionDispatcher>>,
    mut subscribes: Option<FrameSubscribes>,
) {
    let (Some(classify_svc), Some(dispatcher)) = (operation_service, dispatcher) else {
        debug!(
            "dispatcher not configured, dropping message from {:?}",
            conn.id
        );
        return;
    };

    match frame {
        InboundFrame::Envelope(envelope) => {
            dispatch_envelope(
                envelope,
                &conn,
                principal,
                &classify_svc,
                &dispatcher,
                subscribes.as_mut(),
            )
            .await;
        }
        InboundFrame::Unreadable(unreadable) => {
            send_frame(&unreadable.answer(), &conn.tx).await;
        }
        InboundFrame::Message(tg_msg) => {
            dispatch_one_message(
                tg_msg,
                &conn,
                principal,
                &classify_svc,
                &dispatcher,
                subscribes.as_mut(),
            )
            .await;
        }
    }
}

/// Routes one message that is not a transport envelope and answers it.
///
/// An operation batch is split by partition; anything else is classified and
/// dispatched as a single operation. Everything a message can be answered with
/// is decided here, so that a caller holding a message has one place to hand it
/// to and the answer cannot depend on which caller that was.
///
/// With `subscribes`, a `QUERY_SUB` first waits for one of its connection's
/// subscribe slots; without, it is admitted against the node's bound alone. A
/// sync request first waits for one of the node's turns. Returns `true` only
/// when such a wait ended because the connection's token was cancelled: the
/// message was then neither dispatched nor answered.
#[expect(
    clippy::too_many_lines,
    reason = "every answer a message can get is decided in this one place"
)]
async fn dispatch_one_message(
    tg_msg: TopGunMessage,
    conn: &FrameConnection,
    principal: Option<Principal>,
    classify_svc: &OperationService,
    dispatcher: &Arc<PartitionDispatcher>,
    mut subscribes: Option<&mut FrameSubscribes>,
) -> bool {
    let (conn_id, tx) = (conn.id, &conn.tx);

    // Intercept OpBatch messages before generic classify/dispatch.
    // Split by partition so each sub-batch runs on a dedicated partition worker
    // rather than serializing all ops on the single global worker.
    if let TopGunMessage::OpBatch(ref batch_msg) = tg_msg {
        dispatch_op_batch(batch_msg, conn_id, principal, classify_svc, dispatcher, tx).await;
        return false;
    }

    // A live or one-shot subscribe holds a slot of its connection until its
    // subscribe task ends, or until its dispatch returns when the prefix
    // started no task (TG-LIVE-006).
    let slot = match (&tg_msg, subscribes.as_deref_mut()) {
        (TopGunMessage::QuerySub(_), Some(frame)) => {
            match acquire_subscribe_slot(&frame.slots, &conn.cancel).await {
                Some(permit) => Some(SubscribeSlot::new(permit)),
                None => return true,
            }
        }
        _ => None,
    };

    // A sync request waits for its turn instead of being refused, so that the
    // walks of many clients neither lose a part of a map nor fill the global
    // inbox for every other request (TG-SYNC-006). The turn is held until the
    // worker has answered.
    let sync_request = SyncRequest::of(&tg_msg);
    let turn = if sync_request.is_some() || matches!(tg_msg, TopGunMessage::ORMapPushDiff(_)) {
        let turn = tokio::select! {
            biased;
            () = conn.cancel.cancelled() => return true,
            turn = dispatcher.sync_turn() => turn,
        };
        // A connection with every request in flight is not read, so its `PING`
        // waits behind its own sync requests. Their turns show that it is
        // served, and without this the reaper would close a healthy client.
        conn.metadata.write().await.last_heartbeat = Instant::now();
        turn
    } else {
        None
    };

    // A live subscribe sends its snapshot from its own task, which its prefix
    // starts. One shed, or ended by the operation timeout, before the prefix
    // has started it has sent nothing, and the client would wait for the
    // snapshot for ever: it gets the overflow answer, on which it resubscribes
    // (TG-LIVE-001). An overflow follows its snapshot, and a client holds one
    // that comes first until the snapshot arrives (TG-WS-004), so an empty
    // snapshot goes ahead of it.
    let live_query_id = match &tg_msg {
        TopGunMessage::QuerySub(sub) if !sub.payload.snapshot_only => {
            Some(sub.payload.query_id.clone())
        }
        _ => None,
    };
    let query_sub_id = match &tg_msg {
        TopGunMessage::QuerySub(sub) => Some(sub.payload.query_id.clone()),
        _ => None,
    };
    let search_id = SearchId::of(&tg_msg);
    // Read before classification consumes the message.
    let counted = is_counted_query_message(&tg_msg);

    // Classify the message into a typed Operation, and route it into the
    // inbox of its worker (an MPSC channel per worker) without waiting for
    // the answer. Both results are folded into one value so that every
    // outcome passes the single wake below.
    let enqueued = classify_svc
        .classify(tg_msg, None, CallerOrigin::Client)
        .map(|mut op| {
            // Set connection_id for domain services (subscription tracking, heartbeat).
            // Set principal so the authorization middleware can evaluate RBAC without
            // a registry lookup.
            op.set_connection_id(conn_id);
            if let Some(p) = principal.clone() {
                op.set_principal(p);
            }
            if let Operation::QuerySubscribe { ctx, .. } = &mut op {
                ctx.subscribe_slot.clone_from(&slot);
            }
            op
        });
    #[cfg(test)]
    if let Ok(op) = &enqueued {
        dispatcher.test_enqueue_seam(op).await;
    }
    let enqueued = enqueued.map(|op| dispatcher.enqueue(op));

    // The read loop is woken only once this subscribe or unsubscribe is in
    // the global worker's inbox, or was refused there or by classification:
    // the worker runs its inbox in order, so nothing a later frame carries can
    // overtake it, and a refusal still lets the next frame be read without
    // waiting for this task's answers (TG-LIVE-006).
    if let (true, Some(frame)) = (counted, subscribes) {
        frame.handed_on();
    }

    match enqueued {
        Ok(enqueued) => {
            let result = match enqueued {
                Ok(response) => response.await,
                Err(e) => Err(e),
            };
            // A slot the prefix did not take goes back before any answer is
            // sent, so a client that reads its answer finds the slot free.
            drop(slot.as_ref().and_then(SubscribeSlot::take));
            // So does the turn: a client that does not read its answer never
            // keeps one from another client.
            drop(turn);
            match result {
                Ok(resp) => {
                    let sent = send_operation_response(resp, tx).await;
                    if let (Err(e), Some(request)) = (sent, sync_request) {
                        warn!(?request, error = %e, "the answer of a sync request cannot be encoded");
                        let message = "the answer cannot be encoded".to_string();
                        send_frame(&request.failed(500, message), tx).await;
                    }
                }
                Err(e @ (OperationError::Overloaded | OperationError::Timeout { .. }))
                    if live_query_id.is_some() =>
                {
                    let query_id = live_query_id.unwrap_or_default();
                    count_query_sub_failure(&e);
                    let snapshot = TopGunMessage::QueryResp(QueryRespMessage {
                        payload: QueryRespPayload {
                            query_id: query_id.clone(),
                            ..Default::default()
                        },
                    });
                    send_frame(&snapshot, tx).await;
                    let resp = TopGunMessage::QueryResp(QueryRespMessage {
                        payload: QueryRespPayload {
                            query_id,
                            error: Some(
                                "The subscribe ended before its snapshot was sent; \
                                 please resubscribe to get a fresh snapshot."
                                    .to_string(),
                            ),
                            code: Some(QUERY_SNAPSHOT_OVERFLOW.to_string()),
                            ..Default::default()
                        },
                    });
                    send_frame(&resp, tx).await;
                }
                // Every other failure of a `QUERY_SUB` gets an answer the client
                // routes to the query (TG-LIVE-006).
                Err(e) if query_sub_id.is_some() => {
                    let query_id = query_sub_id.unwrap_or_default();
                    count_query_sub_failure(&e);
                    send_frame(&query_sub_failed_frame(&query_id, &e), tx).await;
                }
                // A search that fails gets the error answer of its kind, a shed
                // one instead of the 429 below, which names no request
                // (TG-SRCH-001).
                Err(e) if search_id.is_some() => {
                    debug!("dispatch error for {:?}: {}", conn_id, e);
                    if let Some(id) = search_id {
                        let error = format!("the search could not be served: {}", e.error_kind());
                        send_frame(&id.failed(error), tx).await;
                    }
                }
                // The client waits for the answer of each request of a map's walk,
                // and repeats one it is told has failed (TG-SYNC-006).
                Err(e) if sync_request.is_some() => {
                    debug!("dispatch error for {:?}: {}", conn_id, e);
                    if let Some(request) = sync_request {
                        let message =
                            format!("the sync request could not be served: {}", e.error_kind());
                        send_frame(&request.failed(e.wire_code(), message), tx).await;
                    }
                }
                Err(OperationError::Overloaded) => {
                    // Worker inbox is full; tell the client to back off and retry.
                    let err_msg = TopGunMessage::Error {
                        payload: ErrorPayload {
                            code: 429,
                            message: "server overloaded, try again later".to_string(),
                            details: None,
                        },
                    };
                    if let Ok(bytes) = rmp_serde::to_vec_named(&err_msg) {
                        let _ = tx.send(OutboundMessage::Binary(bytes)).await;
                    }
                }
                Err(e) => {
                    debug!("dispatch error for {:?}: {}", conn_id, e);
                }
            }
        }
        Err(ClassifyError::TransportEnvelope { variant }) => {
            // A top-level BATCH is unpacked by the caller and never gets here.
            // One nested inside an envelope does, and this is where it is
            // refused: an envelope is one level deep.
            debug!(
                "unexpected transport envelope '{}' from {:?}",
                variant, conn_id
            );
        }
        Err(ClassifyError::AuthMessage { variant }) => {
            // AUTH messages from authenticated connections are unexpected
            debug!(
                "ignoring auth message '{}' from already-authenticated {:?}",
                variant, conn_id
            );
        }
        Err(ClassifyError::ServerToClient { variant }) => {
            // Client should not send server-to-client messages
            debug!(
                "ignoring server-to-client message '{}' from {:?}",
                variant, conn_id
            );
        }
        Err(ClassifyError::RequiresPartitionSplit { variant }) => {
            // An operation batch is split above and never classified whole, so
            // this is a routing bug on the server, not a client mistake: say so
            // loudly and send nothing rather than run the batch off its workers.
            warn!(
                "message '{}' from {:?} reached classification without a partition split",
                variant, conn_id
            );
        }
    }
    false
}

/// Which transport a verdict was produced on.
///
/// An enum rather than a string because it is a closed value set that ends up as
/// a metric label: two transports spelling the same label differently would
/// silently split one series into two.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TransportKind {
    /// Persistent client `WebSocket` connection.
    WebSocket,
    /// One-shot HTTP `/sync` request.
    Http,
}

impl TransportKind {
    /// The metric label for this transport.
    pub(crate) fn as_label(self) -> &'static str {
        match self {
            Self::WebSocket => "ws",
            Self::Http => "http",
        }
    }
}

/// Everything the verdict fold needs to dispatch a batch and then re-dispatch a
/// single operation under the *same* contract as the batch pass.
///
/// A struct rather than a parameter list because both transports must supply the
/// identical set, and because `write_concern` / `timeout` travelling together
/// with the dispatcher is what stops a singleton being judged under a different
/// contract than the batch attempt that failed.
pub(crate) struct OpBatchDispatchContext<'a> {
    /// Builds the per-partition `Operation::OpBatch` values.
    pub classify_svc: &'a OperationService,
    /// Routes each operation to its partition worker.
    pub dispatcher: &'a Arc<PartitionDispatcher>,
    /// Transport this batch arrived on; becomes the refusal metric's label.
    pub transport: TransportKind,
    /// Caller origin recorded on every dispatched operation.
    pub caller_origin: CallerOrigin,
    /// Client identifier, where the transport knows one.
    pub client_id: Option<String>,
    /// Authenticated principal, used by the authorization middleware.
    pub principal: Option<Principal>,
    /// Connection the batch arrived on, where the transport has one.
    pub connection_id: Option<ConnectionId>,
    /// Write concern of the originating batch. The singleton pass MUST reuse it.
    pub write_concern: Option<WriteConcern>,
    /// Timeout of the originating batch. The singleton pass MUST reuse it.
    pub timeout: Option<u64>,
}

// ---------------------------------------------------------------------------
// Per-operation refusal metric
// ---------------------------------------------------------------------------

/// Counter: permanent per-operation refusals, labelled by `transport` and `reason`.
///
/// Deliberately a different series from `topgun_operation_errors_total`, which
/// counts failed *pipeline calls*: one refused operation raises that counter
/// twice (the batch call plus the singleton re-dispatch that names the operation)
/// and raises this one exactly once. Reading a refusal count off the
/// pipeline-error counter is the confusion this series exists to prevent.
pub(crate) const METRIC_CLIENT_OP_REFUSALS_TOTAL: &str = "topgun_client_op_refusals_total";

/// Guards the one-time registration of the refusal series' whole label space.
static REFUSAL_SERIES_TOUCHED: std::sync::Once = std::sync::Once::new();

/// Registers every `{transport, reason}` refusal series at zero, once per process.
///
/// A counter that has never been incremented does not render on `/metrics` at
/// all, so without this an operator cannot tell "nothing was refused" from "the
/// refusal instrument is missing" — and reading an absent series as a zero is
/// exactly how a broken instrument passes for a healthy server.
///
/// Called from each transport's connection-setup path rather than at boot, so it
/// runs before that transport's first write while still costing one `Once` check
/// per connection and nothing at all per operation.
pub(crate) fn register_client_op_refusal_series() {
    REFUSAL_SERIES_TOUCHED.call_once(touch_client_op_refusal_series);
}

/// Touches every `transport × reason` series once.
///
/// Split from the `Once` guard so a test can drive it under its own recorder: a
/// process-lifetime `Once` fires for whichever recorder happens to be bound
/// first, which would make an assertion about the registration unrepeatable.
///
/// The label space is the full cross-product, not one series per transport: a
/// query for `{transport="ws", reason="forbidden"}` reads a different series from
/// one carrying `transport` alone, and would find it absent.
fn touch_client_op_refusal_series() {
    for transport in [TransportKind::WebSocket, TransportKind::Http] {
        for reason in ALL_ERROR_KINDS {
            // An `increment(0)` is what puts the series in the exporter's
            // registry; merely resolving the handle does not.
            metrics::counter!(
                METRIC_CLIENT_OP_REFUSALS_TOTAL,
                "transport" => transport.as_label(),
                "reason" => reason,
            )
            .increment(0);
        }
    }
}

// ---------------------------------------------------------------------------
// Verdict fold
// ---------------------------------------------------------------------------

impl OpBatchDispatchContext<'_> {
    /// Builds one dispatchable sub-batch operation under this batch's contract.
    ///
    /// Every field the batch pass used is reapplied here, write concern and
    /// timeout included, so a singleton re-dispatch is judged under the same
    /// contract as the batch attempt that failed. A singleton judged under a
    /// different contract could refuse an operation the batch would have accepted
    /// — and the client would retire a write that was never really refused.
    fn sub_batch_operation(
        &self,
        ops: Vec<topgun_core::messages::ClientOp>,
        partition_id: u32,
    ) -> Operation {
        let mut op = self.classify_svc.classify_op_batch_for_partition(
            ops,
            partition_id,
            self.client_id.clone(),
            self.caller_origin,
            self.write_concern.clone(),
            self.timeout,
        );
        if let Some(connection_id) = self.connection_id {
            op.set_connection_id(connection_id);
        }
        if let Some(principal) = self.principal.clone() {
            op.set_principal(principal);
        }
        op
    }
}

// ---------------------------------------------------------------------------
// Op-origin floors
// ---------------------------------------------------------------------------

/// The partition a floors operation is routed to: its first origin, hashed.
///
/// Floors are node-wide, so the partition only spreads the work. The origin is
/// what both transports have, and every engine mints a random one, so the
/// floors of one principal shared by many engines do not all land on one
/// partition worker, as they would routed by the principal.
fn op_origin_floors_partition(origin: OpOrigin) -> u32 {
    let mut hasher = std::hash::DefaultHasher::new();
    origin.hash(&mut hasher);
    u32::try_from(hasher.finish() % u64::from(PARTITION_COUNT)).expect("below the partition count")
}

/// The op-less operation that carries `floors` to the CRDT service, or `None`
/// when there is nothing to carry.
///
/// Nothing is built without a principal: such a caller has no scope to raise
/// floors under (TG-SYNC-005), and the service would ignore them. Nothing is
/// built for floors that decoded empty either, which carry no evidence and
/// have no first origin to route by.
fn op_origin_floors_operation(
    classify_svc: &OperationService,
    floors: Option<&OpOriginFloors>,
    caller_origin: CallerOrigin,
    principal: Option<&Principal>,
    connection_id: Option<ConnectionId>,
) -> Option<Operation> {
    let principal = principal?;
    let floors = floors?;
    let (first, _) = floors.iter().next()?;
    let mut op = classify_svc.classify_op_batch_for_partition(
        Vec::new(),
        op_origin_floors_partition(first),
        None,
        caller_origin,
        None,
        None,
    );
    // The builder forces `None` on every batch it makes, so the floors are put
    // back from the frame or request they arrived in.
    if let Operation::OpBatch { payload, .. } = &mut op {
        payload.payload.op_origin_floors = Some(floors.clone());
    }
    if let Some(connection_id) = connection_id {
        op.set_connection_id(connection_id);
    }
    op.set_principal(principal.clone());
    Some(op)
}

/// Dispatches the floors a frame or request carries and awaits the outcome,
/// before any of its ops are dispatched, so those ops see the floors raised.
///
/// The outcome is ignored: a floors operation that fails raises nothing and is
/// not retried here, because the client reports its floors again on the next
/// rise and on the next socket (TG-SYNC-005).
pub(crate) async fn dispatch_op_origin_floors(
    classify_svc: &OperationService,
    dispatcher: &PartitionDispatcher,
    floors: Option<&OpOriginFloors>,
    caller_origin: CallerOrigin,
    principal: Option<&Principal>,
    connection_id: Option<ConnectionId>,
) {
    if let Some(op) = op_origin_floors_operation(
        classify_svc,
        floors,
        caller_origin,
        principal,
        connection_id,
    ) {
        let _ = dispatcher.dispatch(op).await;
    }
}

/// Precedence of a transient error for the single `ERROR` frame, lowest first.
///
/// `Unauthorized > Overloaded > Timeout > Internal` — auth first because it names
/// the most actionable cause. A total order at all is the point: the alternative
/// is "whichever sub-batch finished last", which makes the error the client sees
/// depend on a task-completion race.
///
/// Exhaustive with no `_` arm, so a new variant has to be placed in the order
/// deliberately.
fn transient_precedence(error: &OperationError) -> u8 {
    match error {
        OperationError::Unauthorized => 0,
        OperationError::Overloaded => 1,
        OperationError::Timeout { .. } => 2,
        OperationError::Internal(_) => 3,
        // Permanent variants never reach the transient sink. Ranking them last
        // keeps the match exhaustive without a catch-all arm.
        OperationError::Forbidden { .. }
        | OperationError::InvalidMapName { .. }
        | OperationError::SchemaInvalid { .. }
        | OperationError::ValueTooLarge { .. }
        | OperationError::WrongService
        | OperationError::UnknownService { .. } => u8::MAX,
    }
}

/// Precedence of a non-attributed permanent error for the single `ERROR` frame.
///
/// `Forbidden > InvalidMapName > SchemaInvalid > ValueTooLarge > WrongService > UnknownService`.
/// The last two are unreachable for an operation batch — the classifier hardcodes
/// the CRDT service name and the server registers it unconditionally — and are
/// kept in the order so the match needs no `_` arm, which is what makes a future
/// variant a compile error here.
fn batch_error_precedence(error: &OperationError) -> u8 {
    match error {
        OperationError::Forbidden { .. } => 0,
        OperationError::InvalidMapName { .. } => 1,
        OperationError::SchemaInvalid { .. } => 2,
        OperationError::ValueTooLarge { .. } => 3,
        OperationError::WrongService => 4,
        OperationError::UnknownService { .. } => 5,
        // Transient variants have their own sink and their own order.
        OperationError::Unauthorized
        | OperationError::Overloaded
        | OperationError::Timeout { .. }
        | OperationError::Internal(_) => u8::MAX,
    }
}

/// Keeps whichever of the held and the candidate error ranks higher.
///
/// Ties keep the error already held, so the outcome does not depend on the order
/// sub-batches happened to complete in.
fn keep_by_precedence(
    slot: &mut Option<OperationError>,
    candidate: OperationError,
    precedence: fn(&OperationError) -> u8,
) {
    let take_candidate = match slot.as_ref() {
        None => true,
        Some(held) => precedence(&candidate) < precedence(held),
    };
    if take_candidate {
        *slot = Some(candidate);
    }
}

/// Whether a permanently failed sub-batch may be re-dispatched one op at a time.
///
/// Only the four admission refusals qualify — `Forbidden`, `InvalidMapName`,
/// `SchemaInvalid` and `ValueTooLarge`. Each is decided before the batch
/// applies anything, so re-dispatching an operation of that sub-batch cannot
/// apply a write twice (TG-SYNC-003). `UnknownService` / `WrongService` describe
/// server misrouting rather than a defect in any one operation, so splitting them
/// would attribute a server fault to a client's write and make the client retire
/// it forever.
///
/// `Unauthorized` is transient and therefore never reaches this gate: a singleton
/// must not retire a valid operation that will succeed once the connection
/// re-authenticates.
///
/// Exhaustive with no `_` arm, so a future error variant must be classified
/// explicitly rather than silently inheriting either answer.
fn is_redispatchable(error: &OperationError) -> bool {
    match error {
        OperationError::Forbidden { .. }
        | OperationError::InvalidMapName { .. }
        | OperationError::SchemaInvalid { .. }
        | OperationError::ValueTooLarge { .. } => true,
        // One arm, two reasons: the misrouting pair above, and the transient
        // variants, which have their own sink and never reach this gate at all.
        OperationError::UnknownService { .. }
        | OperationError::WrongService
        | OperationError::Unauthorized
        | OperationError::Overloaded
        | OperationError::Timeout { .. }
        | OperationError::Internal(_) => false,
    }
}

/// The acknowledgement entry for one accepted operation.
fn accepted_result(op_id: String) -> topgun_core::messages::OpResult {
    topgun_core::messages::OpResult {
        op_id,
        success: true,
        achieved_level: WriteConcern::APPLIED,
        error: None,
    }
}

/// Dispatches one client batch and returns a per-operation verdict for every
/// operation it could attribute one to.
///
/// This is the single implementation of the verdict fold: both transports call
/// it and then only shape frames from its result, so there is no second place
/// where "which write did the server refuse?" is decided.
///
/// **Why a fold at all.** A sub-batch that fails permanently fails as a whole,
/// so the failure names a partition, not a write. Reporting that to the client
/// as a batch error leaves every operation in the batch un-verdicted, and the
/// client keeps re-sending writes the server will never accept.
///
/// **Contract.**
///
/// - `partition_groups` is taken **by value**, so the association between a
///   sub-batch's operations and its result cannot be lost: an operation that was
///   part of an accepted sub-batch is accepted, and one that was part of a
///   refused sub-batch is a candidate for individual attribution.
/// - Optimistic first: dispatch the sub-batches as-is. A sub-batch that succeeds
///   contributes its operations to `OpOutcome::accepted` — but only if some
///   operation of the batch was refused, because that is the only case in which
///   the acknowledgement names operations individually. See the field's own
///   contract before reading an empty `accepted` as "nothing was accepted".
/// - A sub-batch failing with a **transient** error contributes to
///   `OpOutcome::transient`; the batch stays retryable and nothing is retired.
/// - A sub-batch failing **permanently** is re-dispatched one operation at a
///   time, each as its own singleton batch through the same dispatcher, **in the
///   sub-batch's original order**, and each singleton's own outcome becomes that
///   operation's verdict. Only admission refusals are re-dispatched — the ones
///   proven to be decided before anything is applied — so re-dispatching cannot
///   apply a write twice (TG-SYNC-003).
/// - A permanent error that is **not** re-dispatchable, and a sub-batch holding
///   an operation with no id, both land in `OpOutcome::batch_error` and stay a
///   batch-level error. Attribution that cannot be proven is not guessed.
/// - Every refusal in `OpOutcome::refused` names an operation exactly once, and
///   no operation appears in both `accepted` and `refused` (TG-SYNC-001).
/// - The refusal metric is emitted here, once per refusal, so neither transport
///   can forget to count one.
pub(crate) async fn attribute_permanent_failure_per_op(
    partition_groups: Vec<(u32, Vec<topgun_core::messages::ClientOp>)>,
    cx: &OpBatchDispatchContext<'_>,
) -> crate::service::operation::OpOutcome {
    let mut outcome = OpOutcome::default();

    // Optimistic pass: dispatch every sub-batch concurrently, exactly as an
    // unattributed batch does today.
    let mut join_set = tokio::task::JoinSet::new();
    for (partition_id, group_ops) in partition_groups {
        // The classifier consumes the operations it wraps, so the task keeps its
        // own copy of them. Without one the completion carries only a result, and
        // the sub-batch <-> result association — which decides both "these ops
        // were accepted" and "re-dispatch exactly these ops" — is unrecoverable.
        let sub_op = cx.sub_batch_operation(group_ops.clone(), partition_id);
        let dispatcher = Arc::clone(cx.dispatcher);
        join_set.spawn(async move {
            let result = dispatcher.dispatch(sub_op).await;
            (partition_id, group_ops, result)
        });
    }

    let mut accepted_groups: Vec<(u32, Vec<ClientOp>, OperationResponse)> = Vec::new();
    let mut permanent_failures: Vec<(u32, Vec<ClientOp>, OperationError)> = Vec::new();

    while let Some(joined) = join_set.join_next().await {
        match joined {
            Ok((partition_id, ops, Ok(resp))) => {
                accepted_groups.push((partition_id, ops, resp));
            }
            Ok((partition_id, ops, Err(e))) => match e.disposition() {
                ErrorDisposition::Transient => {
                    keep_by_precedence(&mut outcome.transient, e, transient_precedence);
                }
                ErrorDisposition::Permanent => permanent_failures.push((partition_id, ops, e)),
            },
            Err(join_err) => {
                // A panicked or cancelled worker task names no operation, and
                // `Internal` is transient, so the batch stays retryable.
                keep_by_precedence(
                    &mut outcome.transient,
                    OperationError::Internal(anyhow::anyhow!("join error: {join_err}")),
                    transient_precedence,
                );
            }
        }
    }

    // Sub-batches complete in whatever order the runtime finishes them, so the
    // fallback and the accepted sub-batches are walked in partition order
    // instead: which frames a client receives for one batch must not depend on
    // a task-completion race.
    permanent_failures.sort_by_key(|(partition_id, _, _)| *partition_id);
    accepted_groups.sort_by_key(|(partition_id, _, _)| *partition_id);
    let accepted_ops: Vec<Vec<ClientOp>> = accepted_groups
        .into_iter()
        .map(|(_, ops, resp)| {
            add_answer(&mut outcome, resp);
            ops
        })
        .collect();

    let mut singleton_accepted: Vec<String> = Vec::new();
    for (partition_id, ops, error) in permanent_failures {
        if !is_redispatchable(&error) {
            keep_by_precedence(&mut outcome.batch_error, error, batch_error_precedence);
            continue;
        }
        // An operation with no id cannot be named in a rejection, and guessing
        // which write was refused is worse than reporting that the batch failed.
        // Collecting into `Option<Vec<_>>` yields `None` if ANY op lacks an id.
        let Some(op_ids) = ops
            .iter()
            .map(|op| op.id.clone())
            .collect::<Option<Vec<String>>>()
        else {
            keep_by_precedence(&mut outcome.batch_error, error, batch_error_precedence);
            continue;
        };

        // Sequentially, in the sub-batch's original order: apply order is
        // observable through the Event Journal, so it is part of what the caller
        // sees and not an implementation detail.
        for (op, op_id) in ops.into_iter().zip(op_ids) {
            let singleton = cx.sub_batch_operation(vec![op], partition_id);
            match cx.dispatcher.dispatch(singleton).await {
                Ok(resp) => {
                    singleton_accepted.push(op_id);
                    add_answer(&mut outcome, resp);
                }
                Err(e) => match e.disposition() {
                    ErrorDisposition::Permanent => {
                        metrics::counter!(
                            METRIC_CLIENT_OP_REFUSALS_TOTAL,
                            "transport" => cx.transport.as_label(),
                            "reason" => e.error_kind(),
                        )
                        .increment(1);
                        outcome.refused.push(OpVerdict::Refused {
                            op_id,
                            code: e.wire_code(),
                            reason: format!("{e}"),
                            kind: e.error_kind(),
                        });
                    }
                    ErrorDisposition::Transient => {
                        keep_by_precedence(&mut outcome.transient, e, transient_precedence);
                    }
                },
            }
        }
    }

    // The acknowledgement names individual operations only when some operation
    // was refused: a batch nobody refused anything in is acknowledged by its last
    // id with no `results` at all, so materializing the per-operation vector
    // there would be hot-path cost for something no caller reads.
    if !outcome.refused.is_empty() {
        outcome.accepted = accepted_ops
            .into_iter()
            .flatten()
            .filter_map(|op| op.id)
            .chain(singleton_accepted)
            .map(accepted_result)
            .collect();
    }

    outcome
}

/// Adds what an accepted sub-batch or singleton was answered with to the
/// outcome: the `stamps` and `replayStamps` of its `OP_ACK`, and the removes
/// that stood ahead of it. Both passes of the fold go through here, so neither
/// can keep the acknowledgement and lose what stood ahead of it.
fn add_answer(outcome: &mut OpOutcome, resp: OperationResponse) {
    let mut add_frame = |frame: TopGunMessage| match frame {
        TopGunMessage::OpAck(ack) => {
            outcome
                .stamps
                .extend(ack.payload.stamps.unwrap_or_default());
            outcome
                .replay_stamps
                .extend(ack.payload.replay_stamps.unwrap_or_default());
        }
        TopGunMessage::ServerEvent { payload } => outcome.removed_adds.push(payload),
        // The CRDT service answers a write with nothing else.
        _ => {}
    };
    match resp {
        OperationResponse::Message(frame) => add_frame(*frame),
        OperationResponse::Messages(frames) => frames.into_iter().for_each(add_frame),
        // `Empty`, `NotImplemented` and the other non-message shapes are not
        // the CRDT service's answer to a batch.
        _ => {}
    }
}

/// The `lastId` of a partial acknowledgement: the numeric maximum of the
/// accepted ids, returned in its original spelling. Numeric and not
/// lexicographic, so a reader of an older prefix shape is not told less than was
/// accepted (`"9"` would win over `"10"` lexicographically).
///
/// `None` when no accepted id is decimal; the callers then send the id of the
/// last entry of the accepted list (any accepted id would do), because the
/// client applies a partial acknowledgement by its `results` and never reads
/// its `lastId` (TG-SYNC-004).
pub(crate) fn numeric_max_op_id(accepted: &[topgun_core::messages::OpResult]) -> Option<String> {
    accepted
        .iter()
        .filter_map(|result| result.op_id.parse::<u64>().ok().map(|n| (n, &result.op_id)))
        .max_by_key(|(n, _)| *n)
        .map(|(_, op_id)| op_id.clone())
}

/// Serializes one frame and queues it on the connection's outbound channel.
///
/// `to_vec_named` and not `to_vec`: the client decodes `MsgPack` maps by field
/// name, so an array-encoded frame is unreadable to it.
async fn send_frame(msg: &TopGunMessage, tx: &mpsc::Sender<OutboundMessage>) {
    if let Ok(bytes) = rmp_serde::to_vec_named(msg) {
        let _ = tx.send(OutboundMessage::Binary(bytes)).await;
    }
}

/// Queues one `OP_REJECTED` frame per attributed refusal.
///
/// Called before anything else the exchange sends, and unconditionally: an
/// exchange that also hit a transient error still reports the operations it
/// already reached a verdict on. The outbound channel is FIFO, so queueing these
/// first IS the mechanism behind "a refusal always reaches the client ahead of
/// any acknowledgement" (TG-SYNC-002) — there is no second ordering guard on the
/// server side.
///
/// `permanent` is `true` on every frame this sends: the refusal sink holds only
/// verdicts a retry cannot change, and a client that read a terminal refusal as
/// retryable would re-send the write forever.
async fn send_op_rejected_frames(refused: &[OpVerdict], tx: &mpsc::Sender<OutboundMessage>) {
    for verdict in refused {
        let OpVerdict::Refused {
            op_id,
            code,
            reason,
            ..
        } = verdict;
        let rejected = TopGunMessage::OpRejected(topgun_core::messages::OpRejectedMessage {
            payload: topgun_core::messages::OpRejectedPayload {
                op_id: op_id.clone(),
                reason: reason.clone(),
                code: Some(*code),
                permanent: true,
            },
        });
        send_frame(&rejected, tx).await;
    }
}

/// Splits an `OpBatch` by partition, dispatches all sub-batches concurrently and
/// answers with a per-operation verdict for everything the batch touched.
///
/// Groups the batch's ops by `hash_to_partition(key)`, hands the groups to the
/// shared verdict fold — which dispatches one `Operation::OpBatch` per group and,
/// when a group fails permanently, re-dispatches its operations one at a time to
/// find out which of them the server actually refused — and then only shapes
/// frames from the fold's outcome.
///
/// **Frames, in this order.** Every refusal becomes one `OP_REJECTED`, and all of
/// them precede any acknowledgement (TG-SYNC-002); the outbound channel is FIFO,
/// so queueing them first is the ordering mechanism. Then one `SERVER_EVENT`
/// `OR_REMOVE` per accepted add whose tag is removed, for the same reason ahead
/// of the acknowledgement (TG-OR-009 (e)) and sent whatever follows. Then
/// exactly one of:
///
/// - a transient (or non-attributed permanent) error → one `ERROR` frame and **no
///   acknowledgement**, even when some operations were accepted;
/// - nothing refused → `OP_ACK { lastId, achievedLevel, stamps }` with no
///   `results`;
/// - everything refused → **nothing further**: the last `OP_REJECTED` terminates
///   the exchange, because a batch in which every operation was refused has
///   nothing to acknowledge;
/// - otherwise → one `OP_ACK` naming the accepted operations in `results`.
///
/// **Why no partial acknowledgement beside a transient error.** An `ERROR` leaves
/// the whole batch retryable, and TG-SYNC-001 (c) promises that no operation of
/// such an exchange is marked synced.
async fn dispatch_op_batch(
    batch_msg: &topgun_core::messages::OpBatchMessage,
    conn_id: ConnectionId,
    principal: Option<Principal>,
    classify_svc: &OperationService,
    dispatcher: &Arc<PartitionDispatcher>,
    tx: &mpsc::Sender<OutboundMessage>,
) {
    // Ahead of the empty-batch return, because a frame that carries floors
    // often carries nothing else.
    dispatch_op_origin_floors(
        classify_svc,
        dispatcher,
        batch_msg.payload.op_origin_floors.as_ref(),
        CallerOrigin::Client,
        principal.as_ref(),
        Some(conn_id),
    )
    .await;

    let ops = &batch_msg.payload.ops;

    if ops.is_empty() {
        // No frame at all: an empty batch has no operation to acknowledge, and an
        // acknowledgement naming none matches no batch the client sent, so it
        // would be a frame without a verdict (TG-SYNC-004).
        return;
    }

    // Compute lastId from the last op in the original batch order.
    //
    // The fallback is the id-less residue: only a client that sends operations
    // without ids can reach it, and such a client has no other acknowledgement
    // to wait for. A batch that carries ids is always answered with one of them.
    let last_id = ops
        .last()
        .and_then(|op| op.id.clone())
        .unwrap_or_else(|| "unknown".to_string());

    // Group ops by their partition so each group targets one partition worker.
    let mut partition_groups: HashMap<u32, Vec<topgun_core::messages::ClientOp>> = HashMap::new();
    for op in ops {
        let partition_id = hash_to_partition(&op.key);
        partition_groups
            .entry(partition_id)
            .or_default()
            .push(op.clone());
    }

    let cx = OpBatchDispatchContext {
        classify_svc,
        dispatcher,
        transport: TransportKind::WebSocket,
        caller_origin: CallerOrigin::Client,
        client_id: None,
        principal,
        connection_id: Some(conn_id),
        write_concern: batch_msg.payload.write_concern.clone(),
        timeout: batch_msg.payload.timeout,
    };

    let mut outcome =
        attribute_permanent_failure_per_op(partition_groups.into_iter().collect(), &cx).await;

    send_op_rejected_frames(&outcome.refused, tx).await;
    for payload in std::mem::take(&mut outcome.removed_adds) {
        send_frame(&TopGunMessage::ServerEvent { payload }, tx).await;
    }

    // (i) A transient error outranks a non-attributed permanent one: retrying is
    //     the only response that can still change the outcome.
    if let Some(err) = outcome
        .transient
        .take()
        .or_else(|| outcome.batch_error.take())
    {
        debug!("dispatch_op_batch error for {:?}: {}", conn_id, err);
        let (code, message) = match err {
            OperationError::Overloaded => (429, "server overloaded, try again later".to_string()),
            ref e => (e.wire_code(), format!("{e}")),
        };
        let err_response = TopGunMessage::Error {
            payload: ErrorPayload {
                code,
                message,
                details: None,
            },
        };
        send_frame(&err_response, tx).await;
        return;
    }

    // (ii) Nothing refused — the aggregated acknowledgement, with the stamps
    //      the sub-batches' acks named. `achievedLevel` is set explicitly because
    //      each sub-batch's CRDT merge succeeded in memory, and the per-sub-batch
    //      acks were folded away.
    //
    //      This branch MUST stay ahead of the one below: the fold populates
    //      `accepted` only once something was refused, so an empty `accepted`
    //      here means "not computed", not "nothing was accepted".
    if outcome.refused.is_empty() {
        let ack = TopGunMessage::OpAck(OpAckMessage {
            payload: OpAckPayload {
                last_id,
                achieved_level: Some(WriteConcern::APPLIED),
                results: None,
                stamps: Some(std::mem::take(&mut outcome.stamps)).filter(|s| !s.is_empty()),
                replay_stamps: Some(std::mem::take(&mut outcome.replay_stamps))
                    .filter(|s| !s.is_empty()),
            },
        });
        send_frame(&ack, tx).await;
        return;
    }

    // (iii) Every id-bearing operation was refused: the `OP_REJECTED` frames are
    //       the whole answer. No `OP_ACK` (there is nothing to acknowledge) and
    //       no `ERROR` (the exchange is already explained operation by operation).
    let Some(last_accepted) = outcome.accepted.last() else {
        return;
    };
    let partial_last_id =
        numeric_max_op_id(&outcome.accepted).unwrap_or_else(|| last_accepted.op_id.clone());

    // (iv) Partial: `results` is the authoritative acceptance set, and it is
    //      never empty on this path. Every stamp was named by an accepted
    //      sub-batch or singleton, so it belongs to an operation `results` lists.
    //      The client applies this ack by its `results` and does not read its
    //      `lastId` (TG-SYNC-004), so a `lastId` that is not decimal is harmless.
    let ack = TopGunMessage::OpAck(OpAckMessage {
        payload: OpAckPayload {
            last_id: partial_last_id,
            achieved_level: Some(WriteConcern::APPLIED),
            results: Some(std::mem::take(&mut outcome.accepted)),
            stamps: Some(std::mem::take(&mut outcome.stamps)).filter(|s| !s.is_empty()),
            replay_stamps: Some(std::mem::take(&mut outcome.replay_stamps))
                .filter(|s| !s.is_empty()),
        },
    });
    send_frame(&ack, tx).await;
}

/// Dispatches the inner messages of an unpacked `BATCH` envelope, one at a time.
///
/// Takes the value the read loop built and charged for and reads no envelope
/// bytes of its own: nothing here walks a framing or decodes an item.
async fn dispatch_envelope(
    envelope: UnpackedEnvelope,
    conn: &FrameConnection,
    principal: Option<Principal>,
    classify_svc: &OperationService,
    dispatcher: &Arc<PartitionDispatcher>,
    mut subscribes: Option<&mut FrameSubscribes>,
) {
    let messages = match envelope {
        // Drop the WHOLE frame if it packs more inner items than the cap. This
        // matches the whole-frame token-exhaustion behavior: nothing of an
        // over-long envelope is dispatched, so the client gets one answer for
        // the frame instead of answers for a part of it that it cannot
        // identify. The client is told via an explicit error rather than a
        // silent drop.
        UnpackedEnvelope::OverCap { framed_items } => {
            debug!(
                "batch from {:?} exceeds max inner items ({} > {}); dropping whole frame",
                conn.id, framed_items, MAX_BATCH_INNER_ITEMS
            );
            let err = TopGunMessage::Error {
                payload: ErrorPayload {
                    code: 413,
                    message: "batch exceeds maximum inner item count".to_string(),
                    details: None,
                },
            };
            if let Ok(bytes) = rmp_serde::to_vec_named(&err) {
                let _ = conn.tx.send(OutboundMessage::Binary(bytes)).await;
            }
            return;
        }
        UnpackedEnvelope::Unpacked { messages, .. } => messages,
    };

    for item in messages {
        let inner_msg = match item {
            Ok(msg) => msg,
            Err(unreadable) => {
                send_frame(&unreadable.answer(), &conn.tx).await;
                continue;
            }
        };
        // One inner message at a time, awaited: that is what keeps the answers
        // in envelope order. Handing it to the entry a top-level message takes
        // is what makes the answer the same on both paths (TG-DISP-001).
        let cancelled = dispatch_one_message(
            inner_msg,
            conn,
            principal.clone(),
            classify_svc,
            dispatcher,
            subscribes.as_deref_mut(),
        )
        .await;
        // A cancelled wait admits nothing, not even a later subscribe of the
        // envelope that could take a slot freed meanwhile (TG-LIVE-006).
        if cancelled {
            break;
        }
    }
}

/// The text of an `ERROR` answer that a test wants not to encode: no value is
/// known that the encoder refuses.
#[cfg(test)]
const UNENCODABLE: &str = "unencodable";

/// Sends an `OperationResponse` as outbound WebSocket message(s).
///
/// Exactly three variants put a frame on the wire:
/// - `Message` -> serialize and send as binary frame
/// - `Messages` -> serialize each individually and send as separate frames
/// - `NotImplemented` -> construct `Error` with code 501
///
/// Every other variant sends nothing. In particular this function never builds
/// an operation acknowledgement: that frame is reserved for the answer to an
/// operation batch and is built only where the ids of the answered operations
/// are in hand (TG-SYNC-004). A handler-level counter is not such an id, and a
/// client that received one would retire pending writes the server never applied.
///
/// # Errors
///
/// The one answer of a `Message` cannot be encoded: nothing was sent.
async fn send_operation_response(
    resp: OperationResponse,
    tx: &mpsc::Sender<OutboundMessage>,
) -> Result<(), rmp_serde::encode::Error> {
    match resp {
        OperationResponse::Message(msg) => {
            #[cfg(test)]
            if matches!(&*msg, TopGunMessage::Error { payload } if payload.message == UNENCODABLE) {
                return Err(rmp_serde::encode::Error::Syntax("injected".to_string()));
            }
            let bytes = rmp_serde::to_vec_named(&*msg)?;
            let _ = tx.send(OutboundMessage::Binary(bytes)).await;
        }
        OperationResponse::Messages(msgs) => {
            for msg in msgs {
                if let Ok(bytes) = rmp_serde::to_vec_named(&msg) {
                    let _ = tx.send(OutboundMessage::Binary(bytes)).await;
                }
            }
        }
        OperationResponse::Empty => {
            // No response needed
        }
        // The fixture-only acknowledgement carries a dispatcher counter, not an
        // operation id, so it must never become a frame. The variant exists in
        // test builds only, hence the gate on this arm.
        #[cfg(test)]
        OperationResponse::Ack { .. } => {}
        OperationResponse::NotImplemented {
            service_name,
            call_id: _,
        } => {
            let err_msg = TopGunMessage::Error {
                payload: ErrorPayload {
                    code: 501,
                    message: format!("not implemented: {service_name}"),
                    details: None,
                },
            };
            if let Ok(bytes) = rmp_serde::to_vec_named(&err_msg) {
                let _ = tx.send(OutboundMessage::Binary(bytes)).await;
            }
        }
    }
    Ok(())
}

/// Awaits the outbound task's clean exit, then aborts it if it is wedged.
///
/// The outbound task can stall on a writer whose TCP send-buffer is full (a
/// slow or dead client). We give it a bounded window to drain and close
/// gracefully; if it does not, `abort()` reclaims the task so it cannot linger
/// holding the socket sender and receiver until the OS TCP layer errors.
///
/// A writer that ended by a panic is logged at `ERROR` with the connection:
/// the panic is otherwise visible only as the panic hook's line on stderr,
/// which names no connection.
async fn join_outbound_with_timeout(handle: tokio::task::JoinHandle<()>, conn_id: ConnectionId) {
    let mut handle = handle;
    match tokio::time::timeout(std::time::Duration::from_secs(2), &mut handle).await {
        Err(_) => handle.abort(),
        Ok(Err(error)) if error.is_panic() => {
            tracing::error!(
                conn_id = ?conn_id,
                %error,
                "the writer task of a client connection panicked; the connection is closed"
            );
        }
        Ok(_) => {}
    }
}

/// Drains the outbound mpsc channel and writes each message to the socket.
///
/// On whole-message framing every frame of a queued message is written
/// before the next message is taken off the queue, so wire order is queue
/// order and each queued message is one WebSocket message of any size
/// (`TG-WS-001`). Draining ready messages with `try_recv` only saves a
/// wake-up per message.
///
/// On a chunk-capable connection a message longer than the chunk length is a
/// run of `CHUNK` messages (`TG-WS-002`), and [`interleaving_writer`] lets
/// small messages pass a long answer between its `CHUNK`s (`TG-WS-004`).
///
/// The writer pumps the connection's delta stage before every await of the
/// queue, under the lock a push also takes after it inserts, so an entry
/// staged while the queue was full is pumped by one of the two (TG-LIVE-004).
///
/// Every end of the writer cancels `cancel`, the connection's token
/// (`TG-LIVE-003`).
async fn outbound_task<S>(
    mut sender: S,
    mut rx: mpsc::Receiver<OutboundMessage>,
    framing: OutboundFraming,
    stage: Arc<DeltaStage>,
    cancel: CancellationToken,
) where
    S: Sink<Message> + Unpin,
{
    // A connection whose writer has ended, for any reason (a write error, a
    // written `Close`, a panic, an abort), can receive nothing more, and the
    // live events it is owed would be dropped while its pings keep it
    // registered. Cancelling it makes its read loop end and its teardown remove
    // it and its live registrations, so its client resyncs (`TG-LIVE-003`).
    // A body local, so it drops before the receiver parameter.
    let cancel_on_exit = cancel.drop_guard();
    if let Some(chunk_len) = framing.chunk_len {
        let _ = interleaving_writer(&mut sender, &mut rx, framing, chunk_len, &stage).await;
    } else {
        loop {
            stage.pump();
            let Some(msg) = rx.recv().await else {
                break;
            };
            if send_releasing(&mut sender, msg, framing, &stage)
                .await
                .is_err()
            {
                break;
            }
            while let Ok(msg) = rx.try_recv() {
                if send_releasing(&mut sender, msg, framing, &stage)
                    .await
                    .is_err()
                {
                    return;
                }
            }
        }
    }

    // Cancel before closing: the close of a write half that already failed
    // can park until the kernel gives up on the peer (a client that stopped
    // reading, a full send buffer), and the connection must not stay a silent
    // target meanwhile. The guard still covers the early return, a panic and
    // an abort.
    drop(cancel_on_exit);
    // Gracefully close the WebSocket write half.
    let _ = sender.close().await;
}

/// A writer fault a test arms on one connection: the connection's write half
/// breaks while its read half keeps working.
///
/// `handle_socket` wraps every connection's sink in a [`FaultSink`], which
/// looks up the arming table on each item it is handed (the sink exists
/// before a test can arm it). A connection is keyed by its delta stage's
/// allocation, held as a `Weak` so the address is not reused while armed.
#[cfg(test)]
mod writer_fault {
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Weak};
    use std::task::{Context, Poll};

    use futures_util::sink::Sink;
    use tokio_tungstenite::tungstenite::Message;

    use crate::network::delta_stage::DeltaStage;

    /// What the sink does when the fault fires.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum FaultMode {
        /// Panics inside the writer.
        Panic,
        /// Returns an error, and every later call errors without touching the
        /// inner sink, so no Close frame goes out.
        Error,
        /// As `Error`, but the close of the write half never completes, as a
        /// close parked on a peer that stopped reading.
        ErrorHangingClose,
    }

    #[derive(Debug, Clone, Copy)]
    pub(super) struct WriterFault {
        pub mode: FaultMode,
        /// The fault fires on the `after_frames`-th item handed after arming.
        pub after_frames: usize,
    }

    struct Armed {
        stage: Weak<DeltaStage>,
        fault: WriterFault,
        handed: usize,
        fired: Arc<AtomicUsize>,
    }

    static ARMED: parking_lot::Mutex<Vec<Armed>> = parking_lot::Mutex::new(Vec::new());

    /// Arms `fault` on the connection of `stage`; the returned counter is how
    /// many times it fired.
    pub(super) fn arm_writer_fault(
        stage: &Arc<DeltaStage>,
        fault: WriterFault,
    ) -> Arc<AtomicUsize> {
        let fired = Arc::new(AtomicUsize::new(0));
        let mut armed = ARMED.lock();
        armed.retain(|a| a.stage.strong_count() > 0);
        armed.push(Armed {
            stage: Arc::downgrade(stage),
            fault,
            handed: 0,
            fired: Arc::clone(&fired),
        });
        fired
    }

    /// The mode of the fault armed on `stage` if this item fires it.
    fn fires_now(stage: &Weak<DeltaStage>) -> Option<FaultMode> {
        let mut armed = ARMED.lock();
        let entry = armed.iter_mut().find(|a| a.stage.ptr_eq(stage))?;
        entry.handed += 1;
        if entry.handed != entry.fault.after_frames {
            return None;
        }
        entry.fired.fetch_add(1, Ordering::SeqCst);
        Some(entry.fault.mode)
    }

    #[derive(Debug)]
    pub(super) enum FaultSinkError<E> {
        Inner(E),
        Injected,
    }

    pub(super) struct FaultSink<S> {
        inner: S,
        stage: Weak<DeltaStage>,
        broken: Option<FaultMode>,
    }

    impl<S> FaultSink<S> {
        pub(super) fn new(inner: S, stage: &Arc<DeltaStage>) -> Self {
            Self {
                inner,
                stage: Arc::downgrade(stage),
                broken: None,
            }
        }
    }

    impl<S: Sink<Message> + Unpin> Sink<Message> for FaultSink<S> {
        type Error = FaultSinkError<S::Error>;

        fn poll_ready(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            if self.broken.is_some() {
                return Poll::Ready(Err(FaultSinkError::Injected));
            }
            Pin::new(&mut self.inner)
                .poll_ready(cx)
                .map_err(FaultSinkError::Inner)
        }

        fn start_send(mut self: Pin<&mut Self>, item: Message) -> Result<(), Self::Error> {
            if self.broken.is_some() {
                return Err(FaultSinkError::Injected);
            }
            match fires_now(&self.stage) {
                Some(FaultMode::Panic) => panic!("injected writer fault"),
                Some(mode) => {
                    self.broken = Some(mode);
                    Err(FaultSinkError::Injected)
                }
                None => Pin::new(&mut self.inner)
                    .start_send(item)
                    .map_err(FaultSinkError::Inner),
            }
        }

        fn poll_flush(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            if self.broken.is_some() {
                return Poll::Ready(Err(FaultSinkError::Injected));
            }
            Pin::new(&mut self.inner)
                .poll_flush(cx)
                .map_err(FaultSinkError::Inner)
        }

        fn poll_close(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            match self.broken {
                Some(FaultMode::ErrorHangingClose) => return Poll::Pending,
                Some(_) => return Poll::Ready(Err(FaultSinkError::Injected)),
                None => {}
            }
            Pin::new(&mut self.inner)
                .poll_close(cx)
                .map_err(FaultSinkError::Inner)
        }
    }
}

/// The message types a small message may pass while they are sent as
/// `CHUNK`s (`TG-WS-004`).
///
/// Each is the answer to a client's request: a live or one-shot query's
/// snapshot, a search's answer, a hybrid search's answer. The client holds
/// the later messages of the same subscription until that answer has arrived
/// (the query hold in `QueryManager`, the search handles' pre-response hold),
/// so letting them arrive first changes nothing the client shows. Every other
/// type keeps its place in the queue. Adding a type here is a protocol
/// change: the client must hold that type's followers too.
const PASSABLE_TYPES: [&[u8]; 3] = [b"QUERY_RESP", b"SEARCH_RESP", b"HYBRID_SEARCH_RESP"];

/// How many large messages the interleaving writer holds besides the one it
/// is sending.
///
/// A reconnect that resubscribes eight large queries keeps small messages
/// passing: one is sent and seven wait. A ninth fills the list and the writer
/// stops dequeuing until one completes, which hands the pressure back to the
/// queue's own bound and overflow policy instead of growing a second,
/// unbounded queue.
const MAX_WAITING_LARGE: usize = 8;

/// Whether an outbound message may be passed by smaller ones while it is
/// sent as `CHUNK`s: its `MsgPack` map's first entry is `"type"` and its value
/// is one of [`PASSABLE_TYPES`].
///
/// `Message` is internally tagged, so `rmp_serde::to_vec_named` writes the
/// tag first, as a fixstr. Only that exact prefix is recognised; a message
/// encoded any other way, cut short or of another type keeps its place,
/// which is the order a connection had before passing existed. Nothing past
/// the type's name is read.
fn passable(payload: &[u8]) -> bool {
    let entries = match payload.first() {
        Some(0x80..=0x8f) => payload.get(1..),
        Some(0xde) => payload.get(3..),
        Some(0xdf) => payload.get(5..),
        _ => None,
    };
    let Some(rest) = entries.and_then(|rest| rest.strip_prefix(b"\xa4type")) else {
        return false;
    };
    let Some((&marker, rest)) = rest.split_first() else {
        return false;
    };
    if !(0xa0..=0xbf).contains(&marker) {
        return false;
    }
    rest.get(..usize::from(marker & 0x1f))
        .is_some_and(|name| PASSABLE_TYPES.contains(&name))
}

/// Writes one whole message; a re-snapshot is released once its last byte is
/// written (TG-LIVE-004).
async fn send_releasing<S>(
    sender: &mut S,
    msg: OutboundMessage,
    framing: OutboundFraming,
    stage: &DeltaStage,
) -> Result<(), ()>
where
    S: Sink<Message> + Unpin,
{
    let release = match &msg {
        OutboundMessage::Resnapshot { registration, .. } => Some(*registration),
        _ => None,
    };
    send_outbound_message(sender, msg, framing).await?;
    if let Some(registration) = release {
        stage.release(registration);
    }
    Ok(())
}

/// A message longer than the chunk length that the interleaving writer has
/// dequeued but not started, with the re-snapshot it releases once written.
enum WaitingLarge {
    /// May be passed by small messages once it is sent.
    Passable(Bytes, Option<RegistrationId>),
    /// Sent as all of its `CHUNK`s with nothing between them.
    Ordered(Bytes, Option<RegistrationId>),
}

/// The state of [`interleaving_writer`].
///
/// With no `active` message `waiting` is empty and no `Close` is remembered:
/// the writer then awaits the queue as the whole-message writer does.
#[derive(Default)]
struct Interleave {
    /// The passable message being sent, as its remaining `CHUNK` frames.
    active: Option<ChunkFrames>,
    /// Large messages dequeued while `active` was sent, in queue order: at
    /// most [`MAX_WAITING_LARGE`], and an ordered one only last.
    waiting: VecDeque<WaitingLarge>,
    /// A `Close` dequeued while `active` was sent: written once `active` and
    /// `waiting` are.
    close: Option<OutboundMessage>,
}

impl Interleave {
    /// Whether dequeuing has stopped: an ordered message or a `Close` must
    /// keep everything queued after it behind it, and a full waiting list
    /// leaves the rest in the queue.
    fn stopped(&self) -> bool {
        self.close.is_some()
            || self.waiting.len() >= MAX_WAITING_LARGE
            || matches!(self.waiting.back(), Some(WaitingLarge::Ordered(..)))
    }

    /// Takes one dequeued message: a small one is written at once, a large one
    /// becomes `active` or is sent at once when nothing is active and waits
    /// otherwise, and a `Close` is written when nothing is active and
    /// remembered otherwise. `Err` ends the writer.
    async fn take<S>(
        &mut self,
        sender: &mut S,
        msg: OutboundMessage,
        framing: OutboundFraming,
        chunk_len: usize,
        stage: &DeltaStage,
    ) -> Result<(), ()>
    where
        S: Sink<Message> + Unpin,
    {
        let idle = self.active.is_none();
        // A large message of any binary variant must reach the arms below:
        // `send_outbound_message` would write all of its `CHUNK`s at once, also
        // between the `CHUNK`s of the active message (`TG-WS-004`).
        let (data, release) = match msg {
            OutboundMessage::Binary(data) if data.len() > chunk_len => (Bytes::from(data), None),
            OutboundMessage::Shared(data) if data.len() > chunk_len => (data, None),
            OutboundMessage::Resnapshot {
                bytes,
                registration,
            } if bytes.len() > chunk_len => (Bytes::from(bytes), Some(registration)),
            close @ OutboundMessage::Close(_) if !idle => {
                self.close = Some(close);
                return Ok(());
            }
            msg => return send_releasing(sender, msg, framing, stage).await,
        };
        match (passable(&data), idle) {
            (true, true) => self.active = Some(chunk_frames(data, chunk_len).releasing(release)),
            (true, false) => self
                .waiting
                .push_back(WaitingLarge::Passable(data, release)),
            (false, true) => {
                write_frames(sender, chunk_frames(data, chunk_len)).await?;
                if let Some(registration) = release {
                    stage.release(registration);
                }
            }
            (false, false) => self.waiting.push_back(WaitingLarge::Ordered(data, release)),
        }
        Ok(())
    }
}

/// The writer of a chunk-capable connection (`TG-WS-004`).
///
/// A passable message longer than `chunk_len` is sent one `CHUNK` at a time.
/// After each `CHUNK` the writer takes at most the messages that were ready
/// at that moment (`rx.len()`): it writes the small ones whole, in queue
/// order, and keeps the large ones waiting, so a long answer holds neither
/// acknowledgements nor live events behind it. Bounding each gap by what was
/// ready when it began moves the answer on by one `CHUNK` per gap, even
/// against producers that refill the queue as fast as the writer drains it.
/// Large messages are sent one after another in queue order, never mixed:
/// the client always knows which message a `CHUNK` belongs to, and two
/// answers of one query arrive in the order they were sent. An ordered large
/// message or a `Close` stops dequeuing, so nothing queued after it passes it.
/// While a message is active the writer never awaits the queue, only the
/// socket, so the transfer advances whenever the socket takes bytes.
///
/// The delta stage is pumped before every await of the queue and after each
/// gap; a re-snapshot is released once its last `CHUNK` is written
/// (TG-LIVE-004).
async fn interleaving_writer<S>(
    sender: &mut S,
    rx: &mut mpsc::Receiver<OutboundMessage>,
    framing: OutboundFraming,
    chunk_len: usize,
    deltas: &DeltaStage,
) -> Result<(), ()>
where
    S: Sink<Message> + Unpin,
{
    let mut state = Interleave::default();
    loop {
        let Some(active) = state.active.as_mut() else {
            if let Some(close) = state.close.take() {
                return send_outbound_message(sender, close, framing).await;
            }
            deltas.pump();
            let Some(msg) = rx.recv().await else {
                return Ok(());
            };
            state.take(sender, msg, framing, chunk_len, deltas).await?;
            // A passable message that became active is written next; what is
            // queued behind it is taken only in the gaps between its CHUNKs.
            while state.active.is_none() {
                let Ok(msg) = rx.try_recv() else { break };
                state.take(sender, msg, framing, chunk_len, deltas).await?;
            }
            continue;
        };

        write_chunk(sender, active).await?;
        let finished = active.is_finished();
        if finished {
            if let Some(registration) = active.release {
                deltas.release(registration);
            }
        }
        if !state.stopped() {
            for _ in 0..rx.len() {
                let Ok(msg) = rx.try_recv() else { break };
                state.take(sender, msg, framing, chunk_len, deltas).await?;
                if state.stopped() {
                    break;
                }
            }
        }
        deltas.pump();
        if finished {
            state.active = None;
            match state.waiting.pop_front() {
                Some(WaitingLarge::Passable(data, release)) => {
                    state.active = Some(chunk_frames(data, chunk_len).releasing(release));
                }
                Some(WaitingLarge::Ordered(data, release)) => {
                    write_frames(sender, chunk_frames(data, chunk_len)).await?;
                    if let Some(registration) = release {
                        deltas.release(registration);
                    }
                }
                None => {}
            }
        }
    }
}

/// Writes the next `CHUNK` of `frames`: its frames up to and including the
/// one that ends a flush.
async fn write_chunk<S>(sender: &mut S, frames: &mut ChunkFrames) -> Result<(), ()>
where
    S: Sink<Message> + Unpin,
{
    for (frame, flush) in frames.by_ref() {
        write_frame(sender, frame, flush).await?;
        if flush {
            break;
        }
    }
    Ok(())
}

/// Writes every frame of `frames`.
async fn write_frames<S>(
    sender: &mut S,
    frames: impl Iterator<Item = (Frame, bool)>,
) -> Result<(), ()>
where
    S: Sink<Message> + Unpin,
{
    for (frame, flush) in frames {
        write_frame(sender, frame, flush).await?;
    }
    Ok(())
}

/// Writes one frame, flushing when `flush`.
async fn write_frame<S>(sender: &mut S, frame: Frame, flush: bool) -> Result<(), ()>
where
    S: Sink<Message> + Unpin,
{
    let written = if flush {
        sender.send(Message::Frame(frame)).await
    } else {
        sender.feed(Message::Frame(frame)).await
    };
    written.map_err(|_| ())
}

/// The most unsent bytes the kernel keeps in a client socket's send buffer
/// (`TCP_NOTSENT_LOWAT`), set on Linux by [`tune_client_socket`].
///
/// Unsent bytes are delay ahead of every small message the writer writes
/// later: 16 KiB is 0.13 s at 1 Mbit/s and 0.44 s at 0.3 Mbit/s, where an
/// auto-tuned send buffer of megabytes would be tens of seconds. Bytes in
/// flight are not counted, so the link stays busy as long as the writer
/// refills within one round trip plus the time the link needs for these
/// 16 KiB (131 µs at 1 Gbit/s).
pub const CLIENT_NOTSENT_LOWAT: u32 = 16_384;

/// Prepares an accepted client socket for small messages: none is held back for
/// the acknowledgement of an earlier one (`TCP_NODELAY`), which the peer may
/// delay by tens of milliseconds, and on Linux the unsent bytes ahead of it are
/// bounded by [`CLIENT_NOTSENT_LOWAT`], so a small message the writer passes
/// ahead of a long answer is not queued behind the answer inside the kernel
/// (`TG-WS-004`).
///
/// A failure is logged once per process and option, and the connection is
/// served as before.
pub fn tune_client_socket(stream: &mut tokio::net::TcpStream) {
    static NODELAY_WARNED: std::sync::Once = std::sync::Once::new();
    if let Err(error) = stream.set_nodelay(true) {
        NODELAY_WARNED.call_once(|| {
            warn!(%error, "could not set TCP_NODELAY on a client socket; small messages may wait for the peer's acknowledgement");
        });
    }
    #[cfg(target_os = "linux")]
    {
        static LOWAT_WARNED: std::sync::Once = std::sync::Once::new();
        if let Err(error) =
            socket2::SockRef::from(&*stream).set_tcp_notsent_lowat(CLIENT_NOTSENT_LOWAT)
        {
            LOWAT_WARNED.call_once(|| {
                warn!(%error, "could not bound the unsent bytes of a client socket (TCP_NOTSENT_LOWAT); small messages may wait behind a large answer in the kernel");
            });
        }
    }
}

/// Sends a single outbound message to the WebSocket sender.
///
/// Returns `Ok(())` on success or `Err(())` when the connection should
/// be torn down (send error or Close message).
async fn send_outbound_message<S>(
    sender: &mut S,
    msg: OutboundMessage,
    framing: OutboundFraming,
) -> Result<(), ()>
where
    S: Sink<Message> + Unpin,
{
    let data = match msg {
        OutboundMessage::Binary(data) | OutboundMessage::Resnapshot { bytes: data, .. } => {
            Bytes::from(data)
        }
        OutboundMessage::Shared(data) => data,
        OutboundMessage::Close(reason) => {
            let close_frame = reason.map(|r| CloseFrame {
                code: CloseCode::Normal,
                reason: r.into(),
            });
            let _ = sender.send(Message::Close(close_frame)).await;
            return Err(());
        }
    };
    write_frames(sender, outbound_frames(data, framing)).await
}

/// The most bytes a `CHUNK`'s header can take: a three-entry map, its keys,
/// `"CHUNK"`, the flag and a `bin32` length header are 28 bytes.
const CHUNK_HEADER_MAX: usize = 32;

/// How a client connection's writer frames what it dequeues, fixed when the
/// writer is built.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OutboundFraming {
    /// Largest payload of one frame (`TG-WS-001`).
    fragment_len: usize,
    /// The effective chunk length on a chunk-capable connection, `None` for
    /// whole messages (`TG-WS-002`).
    chunk_len: Option<usize>,
}

impl OutboundFraming {
    /// The framing of a connection, from its settings and whether it opted in
    /// to chunked delivery.
    ///
    /// The chunk length is clamped so that it is never 0 (which would never
    /// consume a message) and so that a `CHUNK`'s header and data each fit one
    /// frame budget: every `CHUNK` is then exactly two frames. When the budget
    /// cannot hold a header (`outbound_fragment_len() < 33`), no connection is
    /// chunked. The `bin32` cap only matters for a write buffer above 4 GiB.
    fn new(connection: &ConnectionConfig, chunked: bool) -> Self {
        let fragment_len = connection.outbound_fragment_len();
        let chunk_len = (chunked && fragment_len > CHUNK_HEADER_MAX).then(|| {
            connection
                .outbound_chunk_len
                .clamp(1, fragment_len - CHUNK_HEADER_MAX)
                .min(u32::MAX as usize)
        });
        Self {
            fragment_len,
            chunk_len,
        }
    }
}

/// The frames of one outbound binary message under `framing`, each with
/// whether it ends a flush.
///
/// A message of at most the chunk length, and every message on whole-message
/// framing, gives the frames of [`message_frames`], each flushed: the bytes
/// of `TG-WS-001`. A longer message on a chunk-capable connection gives its
/// `CHUNK`s from [`chunk_frames`], one flush per `CHUNK`.
fn outbound_frames(payload: Bytes, framing: OutboundFraming) -> OutboundFrames {
    match framing.chunk_len {
        Some(chunk_len) if payload.len() > chunk_len => {
            OutboundFrames::Chunked(chunk_frames(payload, chunk_len))
        }
        _ => OutboundFrames::Whole(message_frames(payload, framing.fragment_len)),
    }
}

/// Iterator behind [`outbound_frames`].
enum OutboundFrames {
    Whole(MessageFrames),
    Chunked(ChunkFrames),
}

impl Iterator for OutboundFrames {
    type Item = (Frame, bool);

    fn next(&mut self) -> Option<(Frame, bool)> {
        match self {
            Self::Whole(frames) => frames.next().map(|frame| (frame, true)),
            Self::Chunked(frames) => frames.next(),
        }
    }
}

/// The `CHUNK` messages of one outbound message (`TG-WS-002`), as frames.
///
/// `CHUNK` `i` carries bytes `[i·chunk_len, min((i+1)·chunk_len, n))` of the
/// message, so none is empty, also at an exact multiple, and only the last
/// has `last = true`. Each `CHUNK` is the `MsgPack` map
/// `{"type": "CHUNK", "last": bool, "data": bin}` written as two frames: a
/// `Binary` frame without `fin` holding everything up to the `data` bytes,
/// then a `Continue` frame with `fin` whose payload is a zero-copy view of the
/// message buffer. The header frame is not flushed on its own, so each `CHUNK`
/// costs one flush.
fn chunk_frames(payload: Bytes, chunk_len: usize) -> ChunkFrames {
    ChunkFrames {
        rest: payload,
        chunk_len,
        data: None,
        release: None,
    }
}

/// Iterator behind [`chunk_frames`]; per `CHUNK` it allocates only the
/// header.
struct ChunkFrames {
    rest: Bytes,
    chunk_len: usize,
    /// The data frame of the `CHUNK` whose header was just yielded.
    data: Option<Frame>,
    /// The re-snapshot these `CHUNK`s carry, released once the last is
    /// written (TG-LIVE-004).
    release: Option<RegistrationId>,
}

impl ChunkFrames {
    /// The same frames, releasing `release` once written.
    fn releasing(mut self, release: Option<RegistrationId>) -> Self {
        self.release = release;
        self
    }

    /// Whether every `CHUNK` has been yielded.
    fn is_finished(&self) -> bool {
        self.rest.is_empty() && self.data.is_none()
    }
}

impl Iterator for ChunkFrames {
    type Item = (Frame, bool);

    fn next(&mut self) -> Option<(Frame, bool)> {
        if let Some(data) = self.data.take() {
            return Some((data, true));
        }
        if self.rest.is_empty() {
            return None;
        }
        let data = self.rest.split_to(self.chunk_len.min(self.rest.len()));
        let header = chunk_header(self.rest.is_empty(), data.len());
        self.data = Some(Frame::message(data, OpCode::Data(OpData::Continue), true));
        Some((
            Frame::message(header, OpCode::Data(OpData::Binary), false),
            false,
        ))
    }
}

/// The `MsgPack` bytes of a `CHUNK` up to its `data` bytes, with the smallest
/// `bin` length header that fits `len`.
fn chunk_header(last: bool, len: usize) -> Bytes {
    let mut header = Vec::with_capacity(CHUNK_HEADER_MAX);
    header.push(0x83); // fixmap, three entries
    header.extend_from_slice(b"\xa4type\xa5CHUNK\xa4last");
    header.push(if last { 0xc3 } else { 0xc2 });
    header.extend_from_slice(b"\xa4data");
    if let Ok(len) = u8::try_from(len) {
        header.push(0xc4);
        header.push(len);
    } else if let Ok(len) = u16::try_from(len) {
        header.push(0xc5);
        header.extend_from_slice(&len.to_be_bytes());
    } else {
        let len = u32::try_from(len).expect("the chunk length is capped at u32::MAX");
        header.push(0xc6);
        header.extend_from_slice(&len.to_be_bytes());
    }
    Bytes::from(header)
}

/// The frames of one outbound binary message, each carrying at most
/// `fragment_len` bytes (`TG-WS-001`).
///
/// A message of at most `fragment_len` bytes, an empty one included, is one
/// `Binary` frame with `fin` set: the frame tungstenite builds for
/// `Message::Binary`, so its bytes on the wire are unchanged, and its payload
/// is moved rather than sliced. A longer message is a `Binary` frame without
/// `fin`, then `Continue` frames, the last with `fin` (RFC 6455 section 5.4).
/// Each payload is a zero-copy view of the one message buffer, and none is
/// empty, also when the length is an exact multiple of `fragment_len`.
fn message_frames(payload: Bytes, fragment_len: usize) -> MessageFrames {
    MessageFrames {
        rest: Some(payload),
        // A zero length would never consume the payload.
        fragment_len: fragment_len.max(1),
        first: true,
    }
}

/// Iterator behind [`message_frames`]; it allocates nothing per message.
struct MessageFrames {
    rest: Option<Bytes>,
    fragment_len: usize,
    first: bool,
}

impl Iterator for MessageFrames {
    type Item = Frame;

    fn next(&mut self) -> Option<Frame> {
        let mut rest = self.rest.take()?;
        let opcode = OpCode::Data(if self.first {
            OpData::Binary
        } else {
            OpData::Continue
        });
        self.first = false;
        if rest.len() <= self.fragment_len {
            return Some(Frame::message(rest, opcode, true));
        }
        let head = rest.split_to(self.fragment_len);
        self.rest = Some(rest);
        Some(Frame::message(head, opcode, false))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::delta_buffer::DeltaBuffer;
    use crate::query::window::LiveWindow;
    use crate::service::domain::journal::{JournalStore, JournalSubscription};
    use crate::service::domain::query::{
        QueryRegistry, QueryService, QuerySubscription, TailEnd, QUERY_FAILED,
        QUERY_LIVE_AGGREGATE_UNSUPPORTED,
    };
    use crate::service::domain::search::{
        HybridSearchSubscription, SearchSubscription, SubscriptionRegistry,
    };
    use std::collections::{BTreeMap, BTreeSet};
    use topgun_core::messages::base::Query;
    use topgun_core::messages::search::SearchOptions;
    use topgun_core::messages::sync::OpStamp;
    use topgun_core::messages::{
        BatchMessage, ClientOp, OpBatchMessage, OpBatchPayload, ServerEventType,
    };
    use topgun_core::types::PrincipalKind;

    /// Frames `body` as one length-prefixed batch inner item (4-byte big-endian
    /// length header + body), matching the wire framing the unpacker expects.
    fn frame_inner_item(body: &[u8]) -> Vec<u8> {
        let len = u32::try_from(body.len()).expect("inner item fits in u32");
        let mut out = len.to_be_bytes().to_vec();
        out.extend_from_slice(body);
        out
    }

    /// Concatenates `n` minimal (empty-body) framed inner items.
    fn pack_n_minimal_items(n: usize) -> Vec<u8> {
        let mut data = Vec::new();
        for _ in 0..n {
            data.extend_from_slice(&frame_inner_item(&[]));
        }
        data
    }

    /// The cost of a frame is the number of ops it carries, however they are
    /// packed. For a transport `Batch` the declared `count` is
    /// attacker-controlled and is not the cost basis — it never reaches the
    /// unpacker, which is handed the envelope's bytes alone.
    #[test]
    fn inbound_op_cost_counts_batch_ops() {
        // A non-batch message costs one token.
        let ping = TopGunMessage::Ping(topgun_core::messages::PingData { timestamp: 0 });
        assert_eq!(message_cost(&ping), 1);

        // An OpBatch costs its op count.
        let three_ops = TopGunMessage::OpBatch(OpBatchMessage {
            payload: OpBatchPayload {
                ops: vec![
                    ClientOp::default(),
                    ClientOp::default(),
                    ClientOp::default(),
                ],
                ..Default::default()
            },
        });
        assert_eq!(message_cost(&three_ops), 3);

        // An empty OpBatch still costs one token (cannot be used to spin for free).
        let empty = TopGunMessage::OpBatch(OpBatchMessage {
            payload: OpBatchPayload::default(),
        });
        assert_eq!(message_cost(&empty), 1);

        // A transport Batch declaring count=1 but packing 50 framed inner items
        // is charged 50, NOT 1 — the declared count is not trusted.
        let amplified = BatchMessage {
            count: 1,
            data: pack_n_minimal_items(50),
        };
        assert_eq!(UnpackedEnvelope::unpack(&amplified.data).cost(), 50);

        // An empty transport Batch (no framed items) still costs one token.
        let empty_batch = BatchMessage {
            count: 0,
            data: vec![],
        };
        assert_eq!(UnpackedEnvelope::unpack(&empty_batch.data).cost(), 1);

        // A transport Batch declaring count=99 but packing only 3 framed items
        // is charged 3 — the cost follows the actual packed count, not the lie.
        let over_declared = BatchMessage {
            count: 99,
            data: pack_n_minimal_items(3),
        };
        assert_eq!(UnpackedEnvelope::unpack(&over_declared.data).cost(), 3);
    }

    /// A floors-carrying `OP_BATCH` with `ops` operations and `floors` entries;
    /// `None` sends no floors field at all.
    fn floors_batch(ops: usize, floors: Option<usize>) -> TopGunMessage {
        let op_origin_floors = floors.map(|n| {
            OpOriginFloors::from_pairs((0..n).map(|i| {
                let origin = OpOrigin::from_hex(&format!("{i:032x}")).expect("a valid origin");
                (origin, 7)
            }))
        });
        TopGunMessage::OpBatch(OpBatchMessage {
            payload: OpBatchPayload {
                ops: vec![ClientOp::default(); ops],
                op_origin_floors,
                ..Default::default()
            },
        })
    }

    /// Every floors entry inserts replay evidence like an operation does, so it
    /// is charged like one (TG-RATE-001, TG-SYNC-005 (i)): the cost is the sum
    /// of operations and decoded entries, at least one.
    #[test]
    fn a_floors_entry_costs_one_token_like_an_operation() {
        assert_eq!(message_cost(&floors_batch(0, Some(1))), 1);
        assert_eq!(message_cost(&floors_batch(0, Some(64))), 64);
        assert_eq!(message_cost(&floors_batch(3, Some(5))), 8);
        assert_eq!(message_cost(&floors_batch(0, Some(0))), 1);
        assert_eq!(message_cost(&floors_batch(3, Some(0))), 3);
        assert_eq!(message_cost(&floors_batch(0, None)), 1);

        // Inside an envelope the floors are charged as they are on their own.
        let mut data = Vec::new();
        for msg in [
            floors_batch(0, Some(5)),
            floors_batch(3, None),
            TopGunMessage::Ping(topgun_core::messages::PingData { timestamp: 0 }),
        ] {
            data.extend_from_slice(&frame_inner_item(
                &rmp_serde::to_vec_named(&msg).expect("inner message serializes"),
            ));
        }
        assert_eq!(UnpackedEnvelope::unpack(&data).cost(), 9);
    }

    /// Disconnect cleanup must drain a connection's standing subscriptions from
    /// every registry wired into `AppState`, not just lock/topic/counter. This
    /// drives `release_session_state` directly and asserts each of the four
    /// later-added registries reports zero subscriptions for the disconnected
    /// connection — the regression that left query/journal/search/hybrid
    /// subscriptions leaked on disconnect.
    #[test]
    fn release_session_state_clears_query_journal_search_hybrid_subscriptions() {
        let conn = ConnectionId(7);

        let query_registry = Arc::new(QueryRegistry::new());
        let journal_store = Arc::new(JournalStore::new(100));
        let search_registry = Arc::new(SubscriptionRegistry::<SearchSubscription>::new());
        let hybrid_registry = Arc::new(SubscriptionRegistry::<HybridSearchSubscription>::new());

        // One subscription per registry, all owned by the same connection.
        let query = Query::default();
        let live_window = Arc::new(LiveWindow::new(
            query.sort.clone().unwrap_or_default(),
            query.limit,
        ));
        query_registry.register(QuerySubscription {
            query_id: "q-1".to_string(),
            connection_id: conn,
            map_name: "users".to_string(),
            query,
            live_window,
            fields: None,
            delta_buffer: Arc::new(DeltaBuffer::new(64)),
        });

        journal_store.subscribe(
            "j-1".to_string(),
            JournalSubscription {
                connection_id: conn,
                map_name: Some("users".to_string()),
                types: None,
                principal: None,
            },
        );

        search_registry.register(SearchSubscription::new(
            "s-1".to_string(),
            conn,
            "users".to_string(),
            "hello".to_string(),
            SearchOptions::default(),
        ));

        hybrid_registry.register(HybridSearchSubscription::new(
            "h-1".to_string(),
            conn,
            "users".to_string(),
            "hello".to_string(),
            Vec::new(),
            10,
            None,
            None,
            false,
            None,
        ));

        // Sanity: each registry holds the connection's subscription before disconnect.
        assert_eq!(query_registry.subscription_count(), 1);
        assert_eq!(journal_store.subscription_count_for_connection(conn), 1);
        assert_eq!(search_registry.get_subscriptions_for_map("users").len(), 1);
        assert_eq!(hybrid_registry.get_subscriptions_for_map("users").len(), 1);

        let state = AppState {
            query_registry: Some(Arc::clone(&query_registry)),
            journal_store: Some(Arc::clone(&journal_store)),
            search_registry: Some(Arc::clone(&search_registry)),
            hybrid_search_registry: Some(Arc::clone(&hybrid_registry)),
            ..AppState::for_test()
        };

        release_session_state(&state, conn);

        assert_eq!(
            query_registry.subscription_count(),
            0,
            "query registry retained subscription after disconnect"
        );
        assert_eq!(
            journal_store.subscription_count_for_connection(conn),
            0,
            "journal store retained subscription after disconnect"
        );
        assert_eq!(
            search_registry.get_subscriptions_for_map("users").len(),
            0,
            "search registry retained subscription after disconnect"
        );
        assert_eq!(
            hybrid_registry.get_subscriptions_for_map("users").len(),
            0,
            "hybrid-search registry retained subscription after disconnect"
        );
    }

    // -----------------------------------------------------------------------
    // Verdict fold: per-operation attribution of a permanent sub-batch failure
    // -----------------------------------------------------------------------

    use crate::network::config::ConnectionConfig;
    use crate::network::connection::ConnectionRegistry;
    use crate::network::rate_limit::SubjectBudgets;
    use crate::network::NetworkConfig;
    use crate::service::config::ServerConfig;
    use crate::service::dispatch::{
        DispatchConfig, DispatchRequest, EnqueueKind, EnqueueRecord, EnqueueTarget,
    };
    use crate::service::domain::crdt::CrdtService;
    use crate::service::domain::schema::SchemaService;
    use crate::service::middleware::pipeline::build_operation_pipeline;
    use crate::service::operation::service_names;
    use crate::service::policy::expr_parser::parse_permission_expr;
    use crate::service::policy::{
        InMemoryPolicyStore, PermissionAction, PermissionPolicy, PolicyEffect, PolicyEvaluator,
        PolicyStore,
    };
    use crate::service::router::OperationRouter;
    use crate::service::security::{SecurityConfig, WriteAdmission};
    use crate::storage::datastores::NullDataStore;
    use crate::storage::factory::RecordStoreFactory;
    use crate::storage::impls::StorageConfig;
    use crate::storage::record::RecordValue;
    use crate::traits::SchemaProvider;
    use metrics_exporter_prometheus::PrometheusBuilder;
    use topgun_core::messages::base::{PredicateNode, PredicateOp};
    use topgun_core::{
        FieldDef, FieldType, LWWRecord, MapSchema, Principal, SystemClock, Timestamp, HLC,
    };

    /// The map every fold test writes to. One map for every op of a sub-batch is
    /// deliberate: it is what makes the fixture model the real refusal. Policy is
    /// evaluated per `(map_name, op_data)`, so two ops on the same map can get
    /// different decisions and the map name does NOT identify the denied write —
    /// a fixture that put the bad op on its own map would let a wrong
    /// implementation (split the sub-batch by map name) pass.
    const FOLD_MAP: &str = "notes";

    /// A map with a registered schema, used by the `SchemaInvalid` case.
    const TYPED_MAP: &str = "typed-notes";

    /// A whole pipeline — router, middleware, dispatcher, CRDT service — wired the
    /// way the server wires it, so the fold is exercised against the real
    /// Authorization middleware rather than a stub that returns `Forbidden`.
    struct FoldFixture {
        classify_svc: OperationService,
        dispatcher: Arc<PartitionDispatcher>,
        factory: Arc<RecordStoreFactory>,
        journal: Arc<JournalStore>,
        conn_id: ConnectionId,
        /// Held so the connection stays registered: the CRDT service snapshots
        /// its metadata on every batch that carries a `connection_id`.
        _connection: Arc<ConnectionHandle>,
        _outbound: mpsc::Receiver<OutboundMessage>,
        /// How many operations reached the domain service. One per sub-batch on
        /// the optimistic pass, plus one per singleton the fallback re-dispatched
        /// — which is what makes "the fallback was never entered" checkable.
        service_calls: Arc<std::sync::atomic::AtomicUsize>,
        /// What the domain service was handed, in arrival order.
        received: ReceivedOps,
        /// The store the middleware's policies are read from, so a case can
        /// change a policy between two writes.
        policy_store: Arc<InMemoryPolicyStore>,
        /// The CRDT service's subscriptions and fan-out lanes, so a case can
        /// subscribe a second connection and wait for its events.
        query_registry: Arc<QueryRegistry>,
        connection_registry: Arc<ConnectionRegistry>,
    }

    impl FoldFixture {
        /// The distinct partition labels the domain service was handed, sorted.
        ///
        /// The label is what the dispatcher picks a worker by, so this is the
        /// routing decision as the service saw it. That a label reaches its
        /// worker is the dispatcher's own test, not this fixture's.
        fn received_partitions(&self) -> Vec<Option<u32>> {
            let mut partitions: Vec<Option<u32>> = self
                .received
                .lock()
                .iter()
                .map(|(partition_id, _)| *partition_id)
                .collect();
            partitions.sort_unstable();
            partitions.dedup();
            partitions
        }

        /// The dispatch context the transports will build, with a write concern
        /// and a timeout set so the singleton pass is exercised carrying them.
        fn cx(&self) -> OpBatchDispatchContext<'_> {
            OpBatchDispatchContext {
                classify_svc: &self.classify_svc,
                dispatcher: &self.dispatcher,
                transport: TransportKind::WebSocket,
                caller_origin: CallerOrigin::Client,
                client_id: None,
                principal: Some(fold_principal()),
                connection_id: Some(self.conn_id),
                write_concern: Some(WriteConcern::APPLIED),
                timeout: Some(5_000),
            }
        }

        /// Whether the durable store holds a live value for `key`.
        async fn holds(&self, map_name: &str, key: &str) -> bool {
            self.factory
                .get_or_create(map_name, hash_to_partition(key))
                .get(key, false)
                .await
                .expect("store read")
                .is_some()
        }

        /// The stamp the durable store holds for an LWW `key`, if it holds one.
        async fn stored_stamp(&self, map_name: &str, key: &str) -> Option<Timestamp> {
            let record = self
                .factory
                .get_or_create(map_name, hash_to_partition(key))
                .get(key, false)
                .await
                .expect("store read")?;
            match record.value {
                RecordValue::Lww { timestamp, .. } => Some(timestamp),
                _ => None,
            }
        }

        /// Keys of every journalled event, in apply order.
        fn journalled_keys(&self) -> Vec<String> {
            self.journal
                .read(0, 1000, None, None)
                .0
                .into_iter()
                .map(|event| event.key)
                .collect()
        }
    }

    /// The authenticated writer every fold test dispatches as.
    fn fold_principal() -> Principal {
        Principal {
            id: "writer-1".to_string(),
            roles: vec!["user".to_string()],
            tenant: None,
            kind: PrincipalKind::User,
        }
    }

    /// The failure a [`SheddingCrdt`] stages for the batch it is aimed at.
    ///
    /// `OperationError` is not `Clone`, and the fixture's service is, so the
    /// staged failure is carried as this discriminant and constructed per call.
    #[derive(Clone, Copy)]
    enum StagedFailure {
        Overloaded,
        Unauthorized,
    }

    impl StagedFailure {
        fn error(self) -> OperationError {
            match self {
                Self::Overloaded => OperationError::Overloaded,
                Self::Unauthorized => OperationError::Unauthorized,
            }
        }
    }

    /// One entry per operation the domain service was handed: the partition it
    /// was labelled with and how many client operations it carried.
    type ReceivedOps = Arc<parking_lot::Mutex<Vec<(Option<u32>, usize)>>>;

    /// A CRDT service that answers its staged failure for any batch or single
    /// write touching `shed_key`, and delegates everything else to the real one.
    /// It also records what it was handed, before deciding either way.
    ///
    /// The production `LoadShedLayer` sheds by semaphore occupancy, which cannot
    /// be aimed at one operation of a sequentially re-dispatched fallback, and
    /// `Unauthorized` is raised by middleware the fixture does not drive per
    /// operation either. What the transport branches on is the error's
    /// disposition, not where it was raised, so the failure is staged at the
    /// service instead — the same `OperationError` value the real raiser
    /// produces.
    #[derive(Clone)]
    struct SheddingCrdt {
        inner: Arc<CrdtService>,
        shed_key: Option<String>,
        staged: StagedFailure,
        calls: Arc<std::sync::atomic::AtomicUsize>,
        received: ReceivedOps,
    }

    impl tower::Service<Operation> for SheddingCrdt {
        type Response = OperationResponse;
        type Error = OperationError;
        type Future = std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<OperationResponse, OperationError>> + Send>,
        >;

        fn poll_ready(
            &mut self,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn call(&mut self, op: Operation) -> Self::Future {
            self.calls.fetch_add(1, Ordering::Relaxed);
            let op_count = match &op {
                Operation::OpBatch { payload, .. } => payload.payload.ops.len(),
                _ => 1,
            };
            self.received.lock().push((op.ctx().partition_id, op_count));
            let sheds = self.shed_key.as_ref().is_some_and(|shed_key| match &op {
                Operation::OpBatch { payload, .. } => payload
                    .payload
                    .ops
                    .iter()
                    .any(|client_op| &client_op.key == shed_key),
                // A single write is shed too, so the failure can be aimed at a
                // message that takes the generic classify-and-dispatch route
                // rather than the batch one.
                Operation::ClientOp { payload, .. } => &payload.payload.key == shed_key,
                _ => false,
            });
            if sheds {
                let staged = self.staged;
                return Box::pin(async move { Err(staged.error()) });
            }
            let mut inner = Arc::clone(&self.inner);
            Box::pin(async move { tower::Service::call(&mut inner, op).await })
        }
    }

    /// Builds the fixture with the given policies and optional map schema.
    ///
    /// An empty policy list leaves the store unconfigured, which is the
    /// evaluator's documented allow-all gate — that is how the schema case gets a
    /// permanent failure raised inside the CRDT service rather than by RBAC.
    async fn build_fold_fixture(
        policies: Vec<PermissionPolicy>,
        schema: Option<(&str, MapSchema)>,
    ) -> FoldFixture {
        build_fold_fixture_shedding(policies, schema, None).await
    }

    /// The same fixture, with the domain service made to shed every batch that
    /// touches `shed_key` so a transient failure can be aimed at one operation.
    async fn build_fold_fixture_shedding(
        policies: Vec<PermissionPolicy>,
        schema: Option<(&str, MapSchema)>,
        shed_key: Option<String>,
    ) -> FoldFixture {
        build_fold_fixture_staging(policies, schema, shed_key, StagedFailure::Overloaded).await
    }

    /// The shedding fixture with the staged failure named, for the cases whose
    /// subject is a disposition other than the transient one.
    async fn build_fold_fixture_staging(
        policies: Vec<PermissionPolicy>,
        schema: Option<(&str, MapSchema)>,
        shed_key: Option<String>,
        staged: StagedFailure,
    ) -> FoldFixture {
        build_fold_fixture_with(policies, schema, shed_key, staged, false, None).await
    }

    /// The staging fixture with the tenant boundary set as given, and the CRDT
    /// service built under `recorder` when one is given, so the replay index's
    /// gauges report to it.
    async fn build_fold_fixture_with(
        policies: Vec<PermissionPolicy>,
        schema: Option<(&str, MapSchema)>,
        shed_key: Option<String>,
        staged: StagedFailure,
        tenancy: bool,
        recorder: Option<&metrics_exporter_prometheus::PrometheusRecorder>,
    ) -> FoldFixture {
        let server_config = Arc::new(ServerConfig::default());
        let factory = Arc::new(RecordStoreFactory::new(
            StorageConfig::default(),
            Arc::new(NullDataStore),
            Vec::new(),
        ));
        let connection_registry = Arc::new(ConnectionRegistry::new());
        let journal = Arc::new(JournalStore::new(1_000));
        let hlc = Arc::new(parking_lot::Mutex::new(HLC::new(
            "fold-test-node".to_string(),
            Box::new(SystemClock),
        )));
        let schema_svc = Arc::new(SchemaService::new());
        let query_registry = Arc::new(QueryRegistry::new());
        if let Some((map_name, map_schema)) = schema {
            schema_svc
                .register_schema(map_name, map_schema)
                .await
                .expect("schema registers");
        }
        let build_crdt = || {
            CrdtService::new(
                Arc::clone(&factory),
                Arc::clone(&connection_registry),
                Arc::new(WriteAdmission::new(
                    Arc::new(SecurityConfig::default()),
                    Arc::clone(&hlc),
                )),
                Arc::clone(&query_registry),
                Arc::clone(&schema_svc) as Arc<dyn SchemaProvider>,
            )
        };
        let crdt = match recorder {
            Some(recorder) => metrics::with_local_recorder(recorder, build_crdt),
            None => build_crdt(),
        };
        let crdt = Arc::new(crdt.with_journal(Arc::clone(&journal)));

        let policy_store = Arc::new(InMemoryPolicyStore::new());
        for policy in policies {
            policy_store
                .upsert_policy(policy)
                .await
                .expect("policy upsert");
        }
        let evaluator = Arc::new(
            PolicyEvaluator::new(Arc::clone(&policy_store) as Arc<dyn PolicyStore>)
                .with_tenancy(tenancy),
        );

        // One worker: every sub-batch and every singleton is served by the same
        // pipeline instance, so nothing in these tests depends on which worker a
        // partition happened to land on.
        let dispatch_config = DispatchConfig {
            worker_count: 1,
            channel_buffer_size: 64,
        };
        let service_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let received: ReceivedOps = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let dispatcher = Arc::new(PartitionDispatcher::new(&dispatch_config, || {
            let mut router = OperationRouter::new();
            router.register(
                service_names::CRDT,
                SheddingCrdt {
                    inner: Arc::clone(&crdt),
                    shed_key: shed_key.clone(),
                    staged,
                    calls: Arc::clone(&service_calls),
                    received: Arc::clone(&received),
                },
            );
            build_operation_pipeline(router, &server_config, Some(Arc::clone(&evaluator)))
        }));

        let (connection, outbound) =
            connection_registry.register(ConnectionKind::Client, &ConnectionConfig::default());
        let conn_id = connection.id;

        FoldFixture {
            classify_svc: OperationService::new(hlc, server_config),
            dispatcher,
            factory,
            journal,
            conn_id,
            _connection: connection,
            _outbound: outbound,
            service_calls,
            received,
            policy_store,
            query_registry,
            connection_registry,
        }
    }

    /// Allow every write to `FOLD_MAP`, except one whose record carries
    /// `blocked: true`.
    ///
    /// Deny-wins, and the deny is selected by the record's own content, so the
    /// denied op is identified by its data and not by its map.
    fn deny_blocked_records() -> Vec<PermissionPolicy> {
        vec![
            PermissionPolicy {
                id: "allow-notes".to_string(),
                map_pattern: FOLD_MAP.to_string(),
                key_pattern: None,
                action: PermissionAction::Write,
                effect: PolicyEffect::Allow,
                condition: None,
            },
            PermissionPolicy {
                id: "deny-blocked".to_string(),
                map_pattern: FOLD_MAP.to_string(),
                key_pattern: None,
                action: PermissionAction::Write,
                effect: PolicyEffect::Deny,
                condition: Some(PredicateNode {
                    op: PredicateOp::Eq,
                    attribute: Some("blocked".to_string()),
                    value: Some(rmpv::Value::Boolean(true)),
                    children: None,
                    value_ref: None,
                }),
            },
        ]
    }

    /// A schema requiring a `name` string, so a record without one is rejected by
    /// the CRDT service itself rather than by the middleware.
    fn required_name_schema() -> MapSchema {
        MapSchema {
            version: 1,
            fields: vec![FieldDef {
                name: "name".to_string(),
                required: true,
                field_type: FieldType::String,
                constraints: None,
            }],
            strict: false,
        }
    }

    /// A client PUT carrying `fields` as its record value.
    fn put_op(
        op_id: &str,
        map_name: &str,
        key: &str,
        fields: Vec<(&str, rmpv::Value)>,
    ) -> ClientOp {
        ClientOp {
            id: Some(op_id.to_string()),
            map_name: map_name.to_string(),
            key: key.to_string(),
            record: Some(Some(LWWRecord {
                value: Some(rmpv::Value::Map(
                    fields
                        .into_iter()
                        .map(|(name, value)| (rmpv::Value::String(name.into()), value))
                        .collect(),
                )),
                timestamp: Timestamp {
                    millis: 1_700_000_000_000,
                    counter: 1,
                    node_id: "fold-test-node".to_string(),
                },
                ttl_ms: None,
            })),
            ..Default::default()
        }
    }

    /// A record the deny policy matches.
    fn blocked_fields() -> Vec<(&'static str, rmpv::Value)> {
        vec![("blocked", rmpv::Value::Boolean(true))]
    }

    /// A record the deny policy does not match.
    fn allowed_fields(name: &str) -> Vec<(&'static str, rmpv::Value)> {
        vec![("name", rmpv::Value::String(name.into()))]
    }

    /// Op ids named by `OpOutcome::accepted`, in the order the fold produced them.
    fn accepted_ids(outcome: &OpOutcome) -> Vec<String> {
        outcome
            .accepted
            .iter()
            .map(|result| result.op_id.clone())
            .collect()
    }

    /// Destructures the single expected refusal.
    fn sole_refusal(outcome: &OpOutcome) -> (String, u32, &'static str) {
        assert_eq!(
            outcome.refused.len(),
            1,
            "expected exactly one refusal, got {:?}",
            outcome.refused
        );
        let OpVerdict::Refused {
            op_id, code, kind, ..
        } = &outcome.refused[0];
        (op_id.clone(), *code, *kind)
    }

    /// A permanently refused sub-batch applies nothing before the fallback, and
    /// the fallback names the refused op without re-applying the accepted ones
    /// (TG-SYNC-003).
    ///
    /// The journal count is the mechanical guard, not a code-reading: every
    /// applied mutation appends exactly one event, so a singleton re-applying
    /// what the batch pass had already applied would show up as two.
    #[tokio::test]
    async fn permanent_subbatch_failure_applied_nothing_before_fallback() {
        let fx = build_fold_fixture(deny_blocked_records(), None).await;
        let ops = vec![
            put_op("101", FOLD_MAP, "k-first", allowed_fields("first")),
            put_op("102", FOLD_MAP, "k-denied", blocked_fields()),
            put_op("103", FOLD_MAP, "k-third", allowed_fields("third")),
        ];
        let partition_id = 7;

        // 1. Zero-applied canary. This is the fold's own batch pass, issued here
        //    so the state BETWEEN the two passes is observable at all — the fold
        //    performs it internally and never exposes the intermediate store.
        let batch_pass = fx.cx().sub_batch_operation(ops.clone(), partition_id);
        let refusal = fx
            .dispatcher
            .dispatch(batch_pass)
            .await
            .expect_err("the whole sub-batch is refused");
        assert!(
            matches!(refusal, OperationError::Forbidden { .. }),
            "expected a middleware refusal, got {refusal:?}"
        );
        for key in ["k-first", "k-denied", "k-third"] {
            assert!(
                !fx.holds(FOLD_MAP, key).await,
                "{key} was applied by a sub-batch that failed permanently"
            );
        }
        assert!(
            fx.journalled_keys().is_empty(),
            "a permanently refused sub-batch journalled something"
        );

        // 2. The fold: two accepted, one refused, nothing else.
        let outcome = attribute_permanent_failure_per_op(vec![(partition_id, ops)], &fx.cx()).await;
        assert_eq!(
            sole_refusal(&outcome),
            ("102".to_string(), 403, "forbidden")
        );
        assert_eq!(accepted_ids(&outcome), vec!["101", "103"]);
        assert!(
            outcome.transient.is_none(),
            "an attributed refusal must not also produce a transient error"
        );
        assert!(
            outcome.batch_error.is_none(),
            "an attributed refusal must not also produce a batch error"
        );

        // 3. Both good ops read back; the refused one did not land.
        assert!(fx.holds(FOLD_MAP, "k-first").await);
        assert!(fx.holds(FOLD_MAP, "k-third").await);
        assert!(!fx.holds(FOLD_MAP, "k-denied").await);

        // 4. Exactly one journal event per accepted op — the double-apply guard.
        assert_eq!(fx.journalled_keys(), vec!["k-first", "k-third"]);
    }

    /// The same fallback attributes a permanent failure raised INSIDE the CRDT
    /// service, not only one raised by the middleware, and carries its own code.
    #[tokio::test]
    async fn permanent_subbatch_failure_applied_nothing_before_fallback_schema_case() {
        let fx = build_fold_fixture(Vec::new(), Some((TYPED_MAP, required_name_schema()))).await;
        let ops = vec![
            put_op("201", TYPED_MAP, "s-first", allowed_fields("first")),
            put_op(
                "202",
                TYPED_MAP,
                "s-invalid",
                vec![("unrelated", rmpv::Value::Integer(1.into()))],
            ),
            put_op("203", TYPED_MAP, "s-third", allowed_fields("third")),
        ];
        let partition_id = 3;

        let batch_pass = fx.cx().sub_batch_operation(ops.clone(), partition_id);
        let refusal = fx
            .dispatcher
            .dispatch(batch_pass)
            .await
            .expect_err("the whole sub-batch is refused");
        assert!(
            matches!(refusal, OperationError::SchemaInvalid { .. }),
            "expected an in-service schema refusal, got {refusal:?}"
        );
        assert!(
            fx.journalled_keys().is_empty(),
            "the validate-all loop must run before the apply loop"
        );

        let outcome = attribute_permanent_failure_per_op(vec![(partition_id, ops)], &fx.cx()).await;
        assert_eq!(
            sole_refusal(&outcome),
            ("202".to_string(), 422, "schema_invalid")
        );
        assert_eq!(accepted_ids(&outcome), vec!["201", "203"]);
        assert_eq!(fx.journalled_keys(), vec!["s-first", "s-third"]);
    }

    /// The singleton pass re-dispatches in the sub-batch's original order.
    ///
    /// Order is observable: each applied op appends one journal event, so the
    /// journal sequence is the dispatch sequence. A fold that re-dispatched in
    /// completion order, or in reverse, would show the two accepted ops swapped.
    #[tokio::test]
    async fn fallback_redispatches_in_original_order() {
        let fx = build_fold_fixture(deny_blocked_records(), None).await;
        // Deliberately ordered so a lexicographic or reversed walk is visible:
        // `z-alpha` is dispatched FIRST and `a-omega` last.
        let ops = vec![
            put_op("301", FOLD_MAP, "z-alpha", allowed_fields("alpha")),
            put_op("302", FOLD_MAP, "m-denied", blocked_fields()),
            put_op("303", FOLD_MAP, "a-omega", allowed_fields("omega")),
        ];

        let outcome = attribute_permanent_failure_per_op(vec![(11, ops)], &fx.cx()).await;

        assert_eq!(sole_refusal(&outcome).0, "302");
        assert_eq!(
            fx.journalled_keys(),
            vec!["z-alpha", "a-omega"],
            "singletons must be re-dispatched in the sub-batch's original order"
        );
        assert_eq!(accepted_ids(&outcome), vec!["301", "303"]);
    }

    /// Reads one labelled counter out of a Prometheus render.
    ///
    /// Matching on the metric name plus every required `label="value"` pair
    /// rather than on a whole formatted line keeps the assertion independent of
    /// the exporter's label ordering.
    fn rendered_labelled_counter(rendered: &str, name: &str, labels: &[(&str, &str)]) -> u64 {
        let matches: Vec<&str> = rendered
            .lines()
            .filter(|line| line.starts_with(&format!("{name}{{")))
            .filter(|line| {
                labels
                    .iter()
                    .all(|(key, value)| line.contains(&format!("{key}=\"{value}\"")))
            })
            .collect();
        assert_eq!(
            matches.len(),
            1,
            "expected exactly one {name} series for {labels:?}, render was:\n{rendered}"
        );
        matches[0]
            .rsplit(' ')
            .next()
            .expect("a value follows the series")
            .parse()
            .expect("counter renders an integer")
    }

    /// Every `transport × reason` refusal series renders at zero before anything
    /// is refused.
    ///
    /// Without the eager touch the series would simply be absent from a scrape,
    /// and an operator cannot tell an absent series from a healthy zero — which
    /// is how a refusal instrument that never fires passes for a server that
    /// never refuses.
    #[test]
    fn refusal_series_registered_at_zero_for_every_transport_and_reason() {
        let recorder = PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        // The process-wide `Once` fires for whichever recorder is bound first, so
        // the touch itself is driven here rather than through the guard.
        metrics::with_local_recorder(&recorder, touch_client_op_refusal_series);
        let rendered = handle.render();

        for transport in ["ws", "http"] {
            for reason in ALL_ERROR_KINDS {
                assert_eq!(
                    rendered_labelled_counter(
                        &rendered,
                        METRIC_CLIENT_OP_REFUSALS_TOTAL,
                        &[("transport", transport), ("reason", reason)],
                    ),
                    0,
                    "series for {transport}/{reason} must render at zero"
                );
            }
        }
    }

    /// The refusals series counts refusals; the pipeline counter counts pipeline
    /// calls, and its `1 + k` arithmetic is pinned so nobody "fixes" it.
    ///
    /// For one refused op in a three-op sub-batch (k = 1) the refusals series
    /// rises by exactly 1, while `topgun_operation_errors_total` rises by 2: the
    /// failed batch call plus the failed singleton. That is correct for a counter
    /// of pipeline-call errors — `MetricsLayer` sits above `AuthorizationLayer`,
    /// so both calls are observed — and "correcting" it to 1 fails this test.
    #[test]
    fn refused_op_metric_arithmetic() {
        let recorder = PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();

        // A current-thread runtime driven from inside the binding: the recorder is
        // a THREAD-local, and the dispatcher's worker — where `MetricsLayer` emits
        // — must be polled on the same thread for the emission to be seen.
        let rendered = metrics::with_local_recorder(&recorder, || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("current-thread runtime");
            rt.block_on(async {
                let fx = build_fold_fixture(deny_blocked_records(), None).await;

                // Pre-write snapshot: the eager registration is what makes this a
                // readable zero rather than an absent series.
                touch_client_op_refusal_series();
                assert_eq!(
                    rendered_labelled_counter(
                        &handle.render(),
                        METRIC_CLIENT_OP_REFUSALS_TOTAL,
                        &[("transport", "ws"), ("reason", "forbidden")],
                    ),
                    0,
                    "the pre-write snapshot must read zero"
                );

                let ops = vec![
                    put_op("401", FOLD_MAP, "m-first", allowed_fields("first")),
                    put_op("402", FOLD_MAP, "m-denied", blocked_fields()),
                    put_op("403", FOLD_MAP, "m-third", allowed_fields("third")),
                ];
                let outcome = attribute_permanent_failure_per_op(vec![(5, ops)], &fx.cx()).await;
                assert_eq!(
                    sole_refusal(&outcome),
                    ("402".to_string(), 403, "forbidden")
                );
            });
            handle.render()
        });

        assert_eq!(
            rendered_labelled_counter(
                &rendered,
                METRIC_CLIENT_OP_REFUSALS_TOTAL,
                &[("transport", "ws"), ("reason", "forbidden")],
            ),
            1,
            "one refused op must count exactly once on the refusals series"
        );
        assert_eq!(
            rendered_labelled_counter(
                &rendered,
                "topgun_operation_errors_total",
                &[("service", service_names::CRDT), ("error", "forbidden")],
            ),
            2,
            "1 + k pipeline-call errors: the batch call plus the refused singleton"
        );
        assert_eq!(
            rendered_labelled_counter(
                &rendered,
                "topgun_operations_total",
                &[("service", service_names::CRDT), ("outcome", "error")],
            ),
            2,
            "the batch call still returns Err, so the outcome label stays 'error'"
        );
    }

    // -----------------------------------------------------------------------
    // Frames: what one exchange puts on the wire
    // -----------------------------------------------------------------------

    /// `n` distinct keys that all hash to the SAME partition.
    ///
    /// `dispatch_op_batch` groups by `hash_to_partition(key)`, so arbitrary keys
    /// would each form their own single-operation sub-batch and the multi-operation
    /// sub-batch these tests exist to exercise would never be built.
    fn keys_in_one_partition(n: usize) -> Vec<String> {
        keys_in_partitions(1, n).remove(0)
    }

    /// `pools` sets of `n` distinct keys, each set hashing to one partition and
    /// no two sets to the same one: the first `pools` partitions to collect `n`
    /// keys, in the order they filled.
    fn keys_in_partitions(pools: usize, n: usize) -> Vec<Vec<String>> {
        let mut buckets: HashMap<u32, Vec<String>> = HashMap::new();
        let mut full = Vec::new();
        for i in 0..100_000_u32 {
            let key = format!("fold-key-{i}");
            let bucket = buckets.entry(hash_to_partition(&key)).or_default();
            bucket.push(key);
            if bucket.len() == n {
                full.push(bucket.clone());
                if full.len() == pools {
                    return full;
                }
            }
        }
        panic!("fewer than {pools} partitions collected {n} keys");
    }

    /// Runs one `OP_BATCH` through the real transport entry point and returns the
    /// frames it queued, in wire order, as raw bytes.
    ///
    /// Bytes rather than decoded messages because one caller asserts the happy
    /// path is byte-identical to what a server without per-operation verdicts
    /// sent, and a decoded comparison cannot see an added-then-defaulted field.
    async fn dispatch_batch_frames(fx: &FoldFixture, ops: Vec<ClientOp>) -> Vec<Vec<u8>> {
        let (tx, mut rx) = mpsc::channel(64);
        let batch = OpBatchMessage {
            payload: OpBatchPayload {
                ops,
                write_concern: Some(WriteConcern::APPLIED),
                timeout: Some(5_000),
                op_origin_floors: None,
            },
        };
        dispatch_op_batch(
            &batch,
            fx.conn_id,
            Some(fold_principal()),
            &fx.classify_svc,
            &fx.dispatcher,
            &tx,
        )
        .await;
        // The sender the handler holds is a borrow of this one; dropping ours
        // closes the channel so the drain terminates.
        drop(tx);

        let mut frames = Vec::new();
        while let Some(outbound) = rx.recv().await {
            let Some(bytes) = outbound.payload() else {
                panic!("an op batch must not close the connection: {outbound:?}")
            };
            frames.push(bytes.to_vec());
        }
        frames
    }

    /// Decodes queued frames back into messages, preserving wire order.
    fn decode_frames(frames: &[Vec<u8>]) -> Vec<TopGunMessage> {
        frames
            .iter()
            .map(|bytes| rmp_serde::from_slice(bytes).expect("a queued frame decodes"))
            .collect()
    }

    /// `(op_id, code, permanent)` of every `OP_REJECTED`, in frame order.
    fn rejections(msgs: &[TopGunMessage]) -> Vec<(String, Option<u32>, bool)> {
        msgs.iter()
            .filter_map(|msg| match msg {
                TopGunMessage::OpRejected(rejected) => Some((
                    rejected.payload.op_id.clone(),
                    rejected.payload.code,
                    rejected.payload.permanent,
                )),
                _ => None,
            })
            .collect()
    }

    /// Every `OP_ACK` payload, in frame order.
    fn ack_payloads(msgs: &[TopGunMessage]) -> Vec<&OpAckPayload> {
        msgs.iter()
            .filter_map(|msg| match msg {
                TopGunMessage::OpAck(ack) => Some(&ack.payload),
                _ => None,
            })
            .collect()
    }

    /// Every `ERROR` payload, in frame order.
    fn error_payloads(msgs: &[TopGunMessage]) -> Vec<&ErrorPayload> {
        msgs.iter()
            .filter_map(|msg| match msg {
                TopGunMessage::Error { payload } => Some(payload),
                _ => None,
            })
            .collect()
    }

    /// The operation ids an acknowledgement covers, as TG-SYNC-001 (b) defines
    /// it: `results` when present, otherwise every id-bearing operation of the
    /// answered batch. Whether a client can read a `results`-less ack is a
    /// separate question, its own accept rule (TG-SYNC-004 (b)).
    fn ack_coverage(ack: &OpAckPayload, batch_ids: &[&str]) -> BTreeSet<String> {
        match ack.results.as_ref() {
            Some(results) => results.iter().map(|result| result.op_id.clone()).collect(),
            None => id_set(batch_ids),
        }
    }

    /// Collects `&str` ids into an owned set, for comparing verdict coverage.
    fn id_set(ids: &[&str]) -> BTreeSet<String> {
        ids.iter().map(|id| (*id).to_string()).collect()
    }

    /// How one generated operation is meant to end, and where it is refused.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum GenOutcome {
        /// An allowed write to `FOLD_MAP`.
        Accept,
        /// A write the deny policy matches: refused 403 by the Authorization
        /// middleware.
        Forbidden,
        /// A `TYPED_MAP` record without `name`: refused 422 inside the CRDT
        /// service.
        SchemaInvalid,
        /// A write to `FOLD_MAP__backup`: refused 400 by the Authorization
        /// middleware (TG-NAME-002).
        InvalidName,
        /// The write the fixture sheds, so its sub-batch fails transiently.
        Transient,
    }

    /// The shape a generated batch is drawn in, so each verdict shape the
    /// oracles check is reached often enough to be counted.
    #[derive(Clone, Copy, Debug)]
    enum GenProfile {
        AllAccept,
        AllRefused,
        /// At least one `Accept` and one refusal-kind op, no `Transient`.
        Mixed,
        /// Exactly one `Transient` op.
        WithTransient,
    }

    /// One generated operation; `pool` is the partition its key hashes to.
    #[derive(Clone, Debug)]
    struct GenOp {
        id: String,
        outcome: GenOutcome,
        pool: usize,
        key: String,
    }

    impl GenOp {
        fn client_op(&self) -> ClientOp {
            match self.outcome {
                GenOutcome::Accept | GenOutcome::Transient => {
                    put_op(&self.id, FOLD_MAP, &self.key, allowed_fields(&self.key))
                }
                GenOutcome::Forbidden => put_op(&self.id, FOLD_MAP, &self.key, blocked_fields()),
                GenOutcome::SchemaInvalid => put_op(
                    &self.id,
                    TYPED_MAP,
                    &self.key,
                    vec![("unrelated", rmpv::Value::Integer(1.into()))],
                ),
                GenOutcome::InvalidName => put_op(
                    &self.id,
                    &format!("{FOLD_MAP}__backup"),
                    &self.key,
                    allowed_fields(&self.key),
                ),
            }
        }
    }

    /// How the model says an exchange ends.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum ModelEnd {
        Error,
        Ack,
        Neither,
    }

    /// The per-operation verdicts the fold's contract promises for a batch.
    struct VerdictModel {
        /// Refused op id -> wire code.
        refused: BTreeMap<String, u32>,
        /// Indices of the ops applied, each exactly once, in batch order.
        applied: Vec<usize>,
        end: ModelEnd,
    }

    /// The model, computed from the batch alone and from the fold's documented
    /// contract, never from its code: a sub-batch (the ops of one partition)
    /// fails permanently when the Authorization middleware refuses one of its
    /// ops, or when it holds a schema-invalid op and is not shed first (the
    /// middleware never polls a shed service it refuses, TG-SYNC-003); a
    /// permanent failure re-dispatches every op of it alone, so each op then
    /// gets its own verdict; a transient failure applies nothing and ends the
    /// exchange in `ERROR` (TG-SYNC-001 (c)).
    fn per_op_model(batch: &[GenOp]) -> VerdictModel {
        let mut refused = BTreeMap::new();
        let mut applied = Vec::new();
        for pool in 0..3 {
            let sub: Vec<usize> = (0..batch.len())
                .filter(|&i| batch[i].pool == pool)
                .collect();
            let has = |outcome: GenOutcome| sub.iter().any(|&i| batch[i].outcome == outcome);
            let auth = has(GenOutcome::Forbidden) || has(GenOutcome::InvalidName);
            let transient = has(GenOutcome::Transient);
            let fallback = auth || (has(GenOutcome::SchemaInvalid) && !transient);
            for &i in &sub {
                let code = match batch[i].outcome {
                    GenOutcome::Accept => {
                        if !transient || fallback {
                            applied.push(i);
                        }
                        continue;
                    }
                    GenOutcome::Transient => continue,
                    GenOutcome::Forbidden => 403,
                    GenOutcome::SchemaInvalid => 422,
                    GenOutcome::InvalidName => 400,
                };
                if fallback {
                    refused.insert(batch[i].id.clone(), code);
                }
            }
        }
        applied.sort_unstable();
        let end = if batch.iter().any(|op| op.outcome == GenOutcome::Transient) {
            ModelEnd::Error
        } else if batch.iter().any(|op| op.outcome == GenOutcome::Accept) {
            ModelEnd::Ack
        } else {
            ModelEnd::Neither
        };
        VerdictModel {
            refused,
            applied,
            end,
        }
    }

    /// The op ids the WebSocket client marks synced after reading `msgs`, a
    /// model of its accept rule (TG-SYNC-004 (b)): an `OP_REJECTED` retires
    /// its op; an ack with `results` flips the successful entries not already
    /// refused; an ack without `results` flips the batch's unrefused ops only
    /// when its `lastId` is, by exact string, the batch's last op id and it
    /// carries `achievedLevel`; an `ERROR` flips nothing. There is no
    /// numeric-prefix reading.
    fn client_rule_flipped(msgs: &[TopGunMessage], batch_ids: &[&str]) -> BTreeSet<String> {
        let mut refused = BTreeSet::new();
        let mut flipped = BTreeSet::new();
        for msg in msgs {
            match msg {
                TopGunMessage::OpRejected(rejected) => {
                    refused.insert(rejected.payload.op_id.clone());
                }
                TopGunMessage::OpAck(ack) => match ack.payload.results.as_ref() {
                    Some(results) => flipped.extend(
                        results
                            .iter()
                            .filter(|result| result.success && !refused.contains(&result.op_id))
                            .map(|result| result.op_id.clone()),
                    ),
                    None => {
                        if batch_ids.last() == Some(&ack.payload.last_id.as_str())
                            && ack.payload.achieved_level.is_some()
                        {
                            flipped.extend(
                                batch_ids
                                    .iter()
                                    .filter(|id| !refused.contains(**id))
                                    .map(|id| (*id).to_string()),
                            );
                        }
                    }
                },
                _ => {}
            }
        }
        flipped
    }

    /// Whether an op id is decimal in the sense of `numeric_max_op_id`, which
    /// picks the partial ack's `lastId`; only the vacuity counters read it.
    fn is_decimal(id: &str) -> bool {
        id.parse::<u64>().is_ok()
    }

    /// Non-decimal id spellings; each is suffixed with the op's index so ids
    /// stay distinct (no two templates share a first character).
    const NON_DECIMAL: [&str; 6] = ["op-a", "x1", "07a", "-3", "1.5", "abc"];

    /// The draws one generated batch is built from: its profile, its op count,
    /// per op a kind draw and a partition pool, the op a profile fix lands
    /// on, per op a decimal id, whether the ids are mixed, per op a spelling
    /// draw and a non-decimal template, and whether a mixed batch gets the
    /// schema tail.
    type BatchDraw = (
        GenProfile,
        usize,
        Vec<u8>,
        Vec<usize>,
        usize,
        Vec<u32>,
        bool,
        Vec<u8>,
        Vec<usize>,
        bool,
    );

    /// Builds the batch a draw describes, its keys taken from `pools` (one
    /// pool per partition, distinct keys) so no key repeats in a batch.
    fn build_generated_batch(draw: &BatchDraw, pools: &[Vec<String>]) -> Vec<GenOp> {
        let (profile, n, kinds, parts, pick, _, _, _, _, schema_tail) = draw;
        let refusal_kind = |draw: u8| match draw % 3 {
            0 => GenOutcome::Forbidden,
            1 => GenOutcome::SchemaInvalid,
            _ => GenOutcome::InvalidName,
        };
        // Schema-invalid ops weigh more than the middleware's refusals
        // here: only a sub-batch the middleware passes reaches the CRDT
        // service's validate-then-apply loop (TG-SYNC-003).
        let mixed_kind = |draw: u8| match draw {
            0..=59 => GenOutcome::Accept,
            60..=84 => GenOutcome::SchemaInvalid,
            85..=92 => GenOutcome::Forbidden,
            _ => GenOutcome::InvalidName,
        };
        // A mixed batch needs room for an accepted and a refused op.
        let n = match profile {
            GenProfile::Mixed => (*n).max(2),
            _ => *n,
        };
        let pick = *pick % n;
        let mut outcomes: Vec<GenOutcome> = kinds[..n]
            .iter()
            .map(|&draw| match profile {
                GenProfile::AllAccept => GenOutcome::Accept,
                GenProfile::AllRefused => refusal_kind(draw),
                GenProfile::Mixed | GenProfile::WithTransient => mixed_kind(draw),
            })
            .collect();
        match profile {
            GenProfile::Mixed => {
                // The shape the validate-then-apply loop is probed by: one
                // partition holding accepted ops and, last, one
                // schema-invalid op (TG-SYNC-003).
                let tail_pool = parts[pick];
                let in_pool: Vec<usize> = (0..n).filter(|&i| parts[i] == tail_pool).collect();
                if *schema_tail && in_pool.len() >= 2 {
                    for &i in &in_pool {
                        outcomes[i] = GenOutcome::Accept;
                    }
                    outcomes[in_pool[in_pool.len() - 1]] = GenOutcome::SchemaInvalid;
                }
                if !outcomes.contains(&GenOutcome::Accept) {
                    outcomes[pick] = GenOutcome::Accept;
                } else if outcomes.iter().all(|o| *o == GenOutcome::Accept) {
                    outcomes[pick] = refusal_kind(kinds[pick]);
                }
            }
            GenProfile::WithTransient => outcomes[pick] = GenOutcome::Transient,
            GenProfile::AllAccept | GenProfile::AllRefused => {}
        }

        let ids = generated_ids(draw, &outcomes);
        let mut next_key = [0_usize; 3];
        (0..n)
            .map(|i| {
                let pool = parts[i];
                let key = pools[pool][next_key[pool]].clone();
                next_key[pool] += 1;
                GenOp {
                    id: ids[i].clone(),
                    outcome: outcomes[i],
                    pool,
                    key,
                }
            })
            .collect()
    }

    /// The ids of a generated batch whose ops end as `outcomes`.
    fn generated_ids(draw: &BatchDraw, outcomes: &[GenOutcome]) -> Vec<String> {
        let (profile, _, _, _, _, decimals, mixed_ids, non_decimal, templates, _) = draw;
        let n = outcomes.len();
        // Ids: all decimal, or (with two ops or more) a mix with at least
        // one of each spelling. Decimal ids are distinct and unordered.
        // A mixed batch leans non-decimal, so its accepted ops often carry
        // no decimal id at all; a shed batch leans decimal, so an op it
        // applies often carries one.
        let non_decimal_below = match profile {
            GenProfile::Mixed => 95,
            _ => 60,
        };
        let mut non_decimal_at: Vec<bool> = if *mixed_ids && n >= 2 {
            non_decimal[..n]
                .iter()
                .map(|&draw| draw < non_decimal_below)
                .collect()
        } else {
            vec![false; n]
        };
        if *mixed_ids && n >= 2 {
            if non_decimal_at.iter().all(|nd| !nd) {
                non_decimal_at[0] = true;
            } else if non_decimal_at.iter().all(|nd| *nd) {
                // The one decimal id goes to a refused op where there is
                // one, so the accepted ops keep their non-decimal ids.
                let decimal_at = outcomes
                    .iter()
                    .position(|o| *o != GenOutcome::Accept)
                    .unwrap_or(0);
                non_decimal_at[decimal_at] = false;
            }
        }
        let mut used = BTreeSet::new();
        (0..n)
            .map(|i| {
                if non_decimal_at[i] {
                    format!("{}{i}", NON_DECIMAL[templates[i]])
                } else {
                    let mut value = decimals[i];
                    while !used.insert(value) {
                        value = (value + 1) % 100_000;
                    }
                    value.to_string()
                }
            })
            .collect()
    }

    /// Runs one generated batch through the real transport entry point on a
    /// fresh fixture and checks the frames, the client's reading of them, the
    /// journal and the store against [`per_op_model`].
    async fn check_generated_case(
        batch: &[GenOp],
    ) -> Result<(), proptest::test_runner::TestCaseError> {
        let model = per_op_model(batch);
        let (fx, msgs) = run_generated_batch(batch).await;

        check_frames(batch, &model, &msgs)?;
        check_client_reading(batch, &model, &msgs)?;
        check_effects(&fx, batch, &model, &msgs).await
    }

    /// Dispatches a generated batch on a fresh fixture that sheds the batch's
    /// transient op, if any, and returns the fixture and the decoded frames.
    async fn run_generated_batch(batch: &[GenOp]) -> (FoldFixture, Vec<TopGunMessage>) {
        let shed_key = batch
            .iter()
            .find(|op| op.outcome == GenOutcome::Transient)
            .map(|op| op.key.clone());

        let mut policies = deny_blocked_records();
        policies.push(PermissionPolicy {
            id: "allow-typed".to_string(),
            map_pattern: TYPED_MAP.to_string(),
            key_pattern: None,
            action: PermissionAction::Write,
            effect: PolicyEffect::Allow,
            condition: None,
        });
        let fx = build_fold_fixture_shedding(
            policies,
            Some((TYPED_MAP, required_name_schema())),
            shed_key,
        )
        .await;
        let ops = batch.iter().map(GenOp::client_op).collect();
        let msgs = decode_frames(&dispatch_batch_frames(&fx, ops).await);
        (fx, msgs)
    }

    /// The frames of one exchange against the model: the rejections, the
    /// exchange's end and the ack's coverage (TG-SYNC-001), the order of
    /// rejections and ack (TG-SYNC-002), and what a client applying its
    /// accept rule marks synced.
    fn check_frames(
        batch: &[GenOp],
        model: &VerdictModel,
        msgs: &[TopGunMessage],
    ) -> Result<(), proptest::test_runner::TestCaseError> {
        use proptest::prelude::*;

        let batch_ids: Vec<&str> = batch.iter().map(|op| op.id.as_str()).collect();
        // TG-SYNC-001 (a): one rejection per refused op, with its
        // code, and none for any other op.
        let rejected = rejections(msgs);
        let mut rejected_ids = BTreeSet::new();
        for (op_id, code, permanent) in &rejected {
            prop_assert!(
                rejected_ids.insert(op_id.clone()),
                "{op_id} rejected twice\nbatch {batch:?}\nframes {msgs:?}"
            );
            prop_assert_eq!(
                (*code, *permanent),
                (model.refused.get(op_id).copied(), true),
                "rejection of {}\nbatch {:?}\nframes {:?}",
                op_id,
                &batch,
                &msgs
            );
        }
        prop_assert_eq!(
            &rejected_ids,
            &model.refused.keys().cloned().collect::<BTreeSet<_>>(),
            "rejected set\nbatch {:?}\nframes {:?}",
            &batch,
            &msgs
        );

        // TG-SYNC-001 (b)/(b')/(c): the exchange ends exactly as
        // the model says, with at most one terminal frame.
        let acks = ack_payloads(msgs);
        let errors = error_payloads(msgs);
        prop_assert_eq!(
            rejected.len() + acks.len() + errors.len(),
            msgs.len(),
            "an op batch answers with rejections, an ack or an error only\nbatch {:?}\nframes {:?}",
            &batch,
            &msgs
        );
        let end = match (acks.len(), errors.len()) {
            (0, 1) => ModelEnd::Error,
            (1, 0) => ModelEnd::Ack,
            (0, 0) => ModelEnd::Neither,
            _ => {
                return Err(TestCaseError::fail(format!(
                    "more than one terminal frame\nbatch {batch:?}\nframes {msgs:?}"
                )))
            }
        };
        prop_assert_eq!(
            end,
            model.end,
            "exchange end\nbatch {:?}\nframes {:?}",
            &batch,
            &msgs
        );
        if let Some(error) = errors.first() {
            prop_assert_eq!(
                error.code,
                429,
                "a shed batch answers 429\nframes {:?}",
                &msgs
            );
        }
        if let Some(ack) = acks.first() {
            let covered = ack_coverage(ack, &batch_ids);
            prop_assert!(
                covered.is_disjoint(&rejected_ids),
                "an op both acknowledged and refused\nbatch {batch:?}\nframes {msgs:?}"
            );
            prop_assert_eq!(
                covered
                    .union(&rejected_ids)
                    .cloned()
                    .collect::<BTreeSet<_>>(),
                id_set(&batch_ids),
                "an op with no verdict\nbatch {:?}\nframes {:?}",
                &batch,
                &msgs
            );
            // TG-SYNC-002: every rejection precedes the ack.
            let ack_at = msgs
                .iter()
                .position(|msg| matches!(msg, TopGunMessage::OpAck(_)))
                .expect("an ack frame");
            prop_assert!(
                msgs[ack_at..]
                    .iter()
                    .all(|msg| !matches!(msg, TopGunMessage::OpRejected(_))),
                "a rejection after the ack\nbatch {batch:?}\nframes {msgs:?}"
            );
        }
        if end == ModelEnd::Neither {
            prop_assert_eq!(
                &rejected_ids,
                &id_set(&batch_ids),
                "an exchange with no ack must reject every op\nbatch {:?}\nframes {:?}",
                &batch,
                &msgs
            );
        }

        Ok(())
    }

    /// What a client applying its accept rule marks synced after an
    /// exchange whose frames [`check_frames`] passed: no refused op
    /// (TG-SYNC-002), nothing after an `ERROR` (TG-SYNC-001 (c)), otherwise
    /// exactly the accepted ops (TG-SYNC-001 (b), as the client reads it).
    fn check_client_reading(
        batch: &[GenOp],
        model: &VerdictModel,
        msgs: &[TopGunMessage],
    ) -> Result<(), proptest::test_runner::TestCaseError> {
        use proptest::prelude::*;

        let batch_ids: Vec<&str> = batch.iter().map(|op| op.id.as_str()).collect();
        let rejected_ids: BTreeSet<String> = rejections(msgs)
            .into_iter()
            .map(|(op_id, _, _)| op_id)
            .collect();
        let flipped = client_rule_flipped(msgs, &batch_ids);
        prop_assert!(
            flipped.is_disjoint(&rejected_ids),
            "a refused op marked synced\nbatch {batch:?}\nframes {msgs:?}"
        );
        if model.end == ModelEnd::Error {
            prop_assert!(
                flipped.is_empty(),
                "an ERROR exchange marked {flipped:?} synced\nbatch {batch:?}\nframes {msgs:?}"
            );
        } else {
            let accepted: BTreeSet<String> = batch
                .iter()
                .filter(|op| op.outcome == GenOutcome::Accept)
                .map(|op| op.id.clone())
                .collect();
            prop_assert_eq!(
                &flipped,
                &accepted,
                "the client marks synced\nbatch {:?}\nframes {:?}",
                &batch,
                &msgs
            );
        }
        Ok(())
    }

    /// The effects of one exchange against the model (TG-SYNC-003): the
    /// journal holds the applied ops, each once, in batch order within a
    /// partition; the store holds them and nothing else of the batch.
    async fn check_effects(
        fx: &FoldFixture,
        batch: &[GenOp],
        model: &VerdictModel,
        msgs: &[TopGunMessage],
    ) -> Result<(), proptest::test_runner::TestCaseError> {
        use proptest::prelude::*;

        let applied_ids: BTreeSet<String> =
            model.applied.iter().map(|&i| batch[i].id.clone()).collect();
        let journal = fx.journalled_keys();
        let mut journal_sorted = journal.clone();
        journal_sorted.sort();
        let mut applied_keys: Vec<String> = model
            .applied
            .iter()
            .map(|&i| batch[i].key.clone())
            .collect();
        applied_keys.sort();
        prop_assert_eq!(
            &journal_sorted,
            &applied_keys,
            "journalled keys\nbatch {:?}\nframes {:?}\njournal {:?}",
            &batch,
            &msgs,
            &journal
        );
        for pool in 0..3 {
            let in_order: Vec<&String> = model
                .applied
                .iter()
                .filter(|&&i| batch[i].pool == pool)
                .map(|&i| &batch[i].key)
                .collect();
            let journalled: Vec<&String> = journal
                .iter()
                .filter(|key| in_order.contains(key))
                .collect();
            prop_assert_eq!(
                &journalled,
                &in_order,
                "apply order in partition pool {}\nbatch {:?}\njournal {:?}",
                pool,
                &batch,
                &journal
            );
        }
        for op in batch {
            let applied = applied_ids.contains(&op.id);
            prop_assert_eq!(
                fx.holds(FOLD_MAP, &op.key).await,
                applied,
                "store holds {} ({:?})\nbatch {:?}\nframes {:?}",
                &op.key,
                op.outcome,
                &batch,
                &msgs
            );
            prop_assert!(
                !fx.holds(TYPED_MAP, &op.key).await,
                "a schema-invalid record was stored: {op:?}\nbatch {batch:?}"
            );
        }
        Ok(())
    }

    /// The vacuity cases of the generated-batch property: what each counts,
    /// and the fewest cases that must reach it in 1024.
    const VACUITY: [(&str, u32); 7] = [
        ("partial ack beside a clean accepted sub-batch", 150),
        (
            "results-less ack whose decimal maximum is not the last id",
            150,
        ),
        ("ERROR beside a refusal and a decimal applied op", 100),
        ("schema-invalid op last after an accepted op", 100),
        ("every op refused", 100),
        ("a non-decimal id", 100),
        ("partial ack with no decimal accepted id", 100),
    ];

    /// Which [`VACUITY`] cases a batch reaches, read off the batch and the
    /// model alone. Each counts only the cases a mutant it guards against can
    /// change.
    fn vacuity_reached(batch: &[GenOp]) -> [bool; 7] {
        let model = per_op_model(batch);
        let batch_ids: Vec<&str> = batch.iter().map(|op| op.id.as_str()).collect();
        let mut reached = [false; 7];
        let partial = model.end == ModelEnd::Ack && !model.refused.is_empty();
        let clean_accepted_sub_batch = (0..3).any(|pool| {
            let sub: Vec<&GenOp> = batch.iter().filter(|op| op.pool == pool).collect();
            sub.iter().any(|op| op.outcome == GenOutcome::Accept)
                && sub.iter().all(|op| op.outcome == GenOutcome::Accept)
        });
        if partial && clean_accepted_sub_batch {
            reached[0] = true;
        }
        let max_decimal = batch
            .iter()
            .filter_map(|op| op.id.parse::<u64>().ok().map(|n| (n, &op.id)))
            .max_by_key(|(n, _)| *n)
            .map(|(_, id)| id.clone());
        if model.end == ModelEnd::Ack
            && model.refused.is_empty()
            && max_decimal.is_some_and(|id| Some(id.as_str()) != batch_ids.last().copied())
        {
            reached[1] = true;
        }
        if model.end == ModelEnd::Error
            && !model.refused.is_empty()
            && model.applied.iter().any(|&i| is_decimal(&batch[i].id))
        {
            reached[2] = true;
        }
        let schema_last_after_accept = (0..3).any(|pool| {
            let sub: Vec<GenOutcome> = batch
                .iter()
                .filter(|op| op.pool == pool)
                .map(|op| op.outcome)
                .collect();
            let schema_count = sub
                .iter()
                .filter(|o| **o == GenOutcome::SchemaInvalid)
                .count();
            schema_count == 1
                && sub.last() == Some(&GenOutcome::SchemaInvalid)
                && sub.contains(&GenOutcome::Accept)
                && sub
                    .iter()
                    .all(|o| matches!(o, GenOutcome::Accept | GenOutcome::SchemaInvalid))
        });
        if schema_last_after_accept {
            reached[3] = true;
        }
        if model.end == ModelEnd::Neither {
            reached[4] = true;
        }
        if batch.iter().any(|op| !is_decimal(&op.id)) {
            reached[5] = true;
        }
        if partial && model.applied.iter().all(|&i| !is_decimal(&batch[i].id)) {
            reached[6] = true;
        }
        reached
    }

    /// Generated batches over the real transport entry point get exactly the
    /// verdicts a per-op model of the fold's contract predicts: the
    /// `OP_REJECTED` set, its codes and the exchange's end (TG-SYNC-001), every
    /// rejection ahead of the ack and never covered by it (TG-SYNC-002), what
    /// a client applying its accept rule marks synced, and an applied set the
    /// journal and the store hold each once, in batch order per partition
    /// (TG-SYNC-003).
    ///
    /// Batches span up to three partitions, carry decimal ids in random order
    /// and non-decimal ids, and put the refused and the shed op anywhere.
    /// Excluded: id-less ops (outside TG-SYNC-001 (b)/(b'), the row's stated
    /// residue, TODO-665 item 5); duplicate ids in one batch (the SDK never
    /// sends them, and TG-SYNC-001 counts verdicts per id); `opOrigin` (replay
    /// de-duplication, TG-SYNC-005, is another row's subject).
    ///
    /// Run under a fixed generator, with a fresh fixture per case so no case
    /// sees another's writes.
    #[test]
    fn op_batch_verdicts_match_a_per_op_model_for_generated_batches() {
        use proptest::prelude::*;
        use proptest::test_runner::{Config, RngAlgorithm, TestRng, TestRunner};
        use std::cell::Cell;

        let profile = prop_oneof![
            25 => Just(GenProfile::AllAccept),
            12 => Just(GenProfile::AllRefused),
            38 => Just(GenProfile::Mixed),
            25 => Just(GenProfile::WithTransient),
        ];
        let case = (
            profile,
            1_usize..=12,
            proptest::collection::vec(0_u8..100, 12),
            proptest::collection::vec(0_usize..3, 12),
            0_usize..12,
            proptest::collection::vec(0_u32..100_000, 12),
            prop_oneof![3 => Just(false), 7 => Just(true)],
            proptest::collection::vec(0_u8..100, 12),
            proptest::collection::vec(0_usize..NON_DECIMAL.len(), 12),
            any::<bool>(),
        );
        let pools = keys_in_partitions(3, 12);
        let counts: [Cell<u32>; 7] = std::array::from_fn(|_| Cell::new(0));

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime builds");
        let mut runner = TestRunner::new_with_rng(
            Config {
                cases: 1024,
                failure_persistence: None,
                ..Config::default()
            },
            TestRng::deterministic_rng(RngAlgorithm::ChaCha),
        );
        runner
            .run(&case, |draw: BatchDraw| {
                let batch = build_generated_batch(&draw, &pools);
                rt.block_on(check_generated_case(&batch))?;
                for (count, reached) in counts.iter().zip(vacuity_reached(&batch)) {
                    count.set(count.get() + u32::from(reached));
                }
                Ok(())
            })
            .expect("every generated batch gets the modelled verdicts");

        let report: Vec<(&str, u32, u32)> = VACUITY
            .iter()
            .zip(&counts)
            .map(|(&(what, floor), count)| (what, count.get(), floor))
            .collect();
        eprintln!("vacuity counters (case, count, floor): {report:?}");
        for &(what, count, floor) in &report {
            assert!(
                count >= floor,
                "only {count} cases with {what} (need {floor}): {report:?}"
            );
        }
    }

    // ---- Pinned inputs of the generated verdict property ----

    /// A pinned op of the generated property: the key is the `index`-th of key
    /// pool `pool` of `keys_in_partitions(3, 12)`, as the property drew it.
    fn pinned_op(id: &str, outcome: GenOutcome, pool: usize, index: usize) -> GenOp {
        GenOp {
            id: id.to_string(),
            outcome,
            pool,
            key: keys_in_partitions(3, 12)[pool][index].clone(),
        }
    }

    /// A batch nothing was refused in is acknowledged by the id of its last
    /// operation, which is what a client matches against the batch it sent, not
    /// by the largest id it holds (TG-SYNC-001 (b), read the TG-SYNC-004 (b) way).
    #[tokio::test]
    async fn a_results_less_ack_names_the_batch_s_last_id_not_its_largest() {
        let ids = ["0", "1", "2", "44112", "3"];
        let batch: Vec<GenOp> = ids
            .iter()
            .enumerate()
            .map(|(index, id)| pinned_op(id, GenOutcome::Accept, 0, index))
            .collect();

        let (_fx, msgs) = run_generated_batch(&batch).await;

        let acks = ack_payloads(&msgs);
        assert_eq!(acks.len(), 1, "one acknowledgement: {msgs:?}");
        assert!(acks[0].results.is_none(), "nothing refused, no results");
        assert_eq!(acks[0].last_id, "3", "lastId is the batch's last id");
        assert_eq!(client_rule_flipped(&msgs, &ids), id_set(&ids));
    }

    /// A transient failure ends the exchange in `ERROR` and nothing else, even
    /// when another sub-batch was refused in part and its other ops were
    /// applied: no op of an `ERROR` exchange is marked synced (TG-SYNC-001 (c)).
    #[tokio::test]
    async fn a_transient_failure_beside_a_partly_refused_sub_batch_acknowledges_nothing() {
        let batch = vec![
            pinned_op("0", GenOutcome::Accept, 0, 0),
            pinned_op("1", GenOutcome::Accept, 0, 1),
            pinned_op("2", GenOutcome::Accept, 0, 2),
            pinned_op("3", GenOutcome::Accept, 0, 3),
            pinned_op("4", GenOutcome::SchemaInvalid, 0, 4),
            pinned_op("5", GenOutcome::Transient, 1, 0),
        ];
        let ids: Vec<&str> = batch.iter().map(|op| op.id.as_str()).collect();

        let (_fx, msgs) = run_generated_batch(&batch).await;

        assert_eq!(rejections(&msgs), vec![("4".to_string(), Some(422), true)]);
        assert_eq!(error_payloads(&msgs).len(), 1, "one ERROR: {msgs:?}");
        assert!(ack_payloads(&msgs).is_empty(), "no ack beside an ERROR");
        assert!(client_rule_flipped(&msgs, &ids).is_empty());
    }

    /// A sub-batch whose last op fails schema validation applies none of its
    /// ops in the batch pass, so the fallback applies each op before it exactly
    /// once (TG-SYNC-003).
    #[tokio::test]
    async fn a_schema_refusal_last_in_its_sub_batch_applies_the_ops_before_it_once() {
        let batch = vec![
            pinned_op("0", GenOutcome::Accept, 0, 0),
            pinned_op("1", GenOutcome::Accept, 0, 1),
            pinned_op("2", GenOutcome::SchemaInvalid, 0, 2),
        ];

        let (fx, msgs) = run_generated_batch(&batch).await;

        assert_eq!(rejections(&msgs), vec![("2".to_string(), Some(422), true)]);
        assert_eq!(
            fx.journalled_keys(),
            vec![batch[0].key.clone(), batch[1].key.clone()],
            "each accepted op is applied once, in batch order"
        );
        let acks = ack_payloads(&msgs);
        assert_eq!(acks.len(), 1, "one partial acknowledgement: {msgs:?}");
        assert_eq!(ack_coverage(acks[0], &["0", "1", "2"]), id_set(&["0", "1"]));
    }

    /// Every operation of a mixed batch reaches exactly one terminal verdict, and
    /// the two channels partition the batch (TG-SYNC-001 clauses (a) and (b)).
    ///
    /// Coverage is computed by the TG-SYNC-001 (b) definition rather than read
    /// off the frames' shape, so an acknowledgement without `results` covers the
    /// whole batch, refused operation included, and fails here.
    #[tokio::test]
    async fn op_batch_every_op_gets_exactly_one_terminal_verdict() {
        let fx = build_fold_fixture(deny_blocked_records(), None).await;
        let keys = keys_in_one_partition(3);
        let ops = vec![
            put_op("501", FOLD_MAP, &keys[0], allowed_fields("first")),
            put_op("502", FOLD_MAP, &keys[1], blocked_fields()),
            put_op("503", FOLD_MAP, &keys[2], allowed_fields("third")),
        ];
        let batch_ids = ["501", "502", "503"];

        let msgs = decode_frames(&dispatch_batch_frames(&fx, ops).await);

        let rejected = rejections(&msgs);
        assert_eq!(rejected, vec![("502".to_string(), Some(403), true)]);
        let refused: BTreeSet<String> = rejected.into_iter().map(|(op_id, _, _)| op_id).collect();

        let acks = ack_payloads(&msgs);
        assert_eq!(acks.len(), 1, "one exchange acknowledges at most once");
        let covered = ack_coverage(acks[0], &batch_ids);

        assert!(
            covered.is_disjoint(&refused),
            "an operation must not be both acknowledged and refused: {covered:?} vs {refused:?}"
        );
        assert_eq!(
            covered.union(&refused).cloned().collect::<BTreeSet<_>>(),
            id_set(&batch_ids),
            "every id-bearing operation of the batch must carry a verdict"
        );
        assert!(
            error_payloads(&msgs).is_empty(),
            "an attributed refusal is not also a batch error"
        );
        assert_eq!(
            acks[0].last_id, "503",
            "lastId is the numeric max accepted id"
        );
    }

    /// A batch in which every operation is refused is answered by the
    /// `OP_REJECTED` frames and nothing else (TG-SYNC-001 clause (b')).
    ///
    /// The last rejection terminates the exchange: there is nothing to
    /// acknowledge, and an `ERROR` frame would report a batch-level failure for
    /// an exchange already explained operation by operation.
    #[tokio::test]
    async fn op_batch_all_refused_emits_rejections_and_no_ack() {
        let fx = build_fold_fixture(deny_blocked_records(), None).await;
        let keys = keys_in_one_partition(2);
        let ops = vec![
            put_op("601", FOLD_MAP, &keys[0], blocked_fields()),
            put_op("602", FOLD_MAP, &keys[1], blocked_fields()),
        ];

        let msgs = decode_frames(&dispatch_batch_frames(&fx, ops).await);

        assert!(
            ack_payloads(&msgs).is_empty(),
            "an all-refused batch has nothing to acknowledge"
        );
        assert!(
            error_payloads(&msgs).is_empty(),
            "the refusals already explain the exchange"
        );
        let rejected = rejections(&msgs);
        assert_eq!(rejected.len(), 2, "one rejection per operation");
        let named: BTreeSet<String> = rejected.iter().map(|(op_id, _, _)| op_id.clone()).collect();
        assert_eq!(
            named,
            id_set(&["601", "602"]),
            "each operation is named in exactly one rejection"
        );
        for (op_id, code, permanent) in rejected {
            assert_eq!(code, Some(403), "{op_id} was refused by policy");
            assert!(permanent, "{op_id} must not be presented as retryable");
        }
    }

    /// A transient failure during the fallback leaves the operations after it
    /// with no verdict at all, and acknowledges nothing (TG-SYNC-001 clause (c)).
    ///
    /// Two predicates carry the clause. The rejections already determined are
    /// delivered, and NO acknowledgement is sent — and since `handleOpAck` is the
    /// only client-side site that marks an operation synced, zero `OP_ACK` on the
    /// wire is precisely "no operation of this exchange was marked synced". The
    /// accepted-but-unacknowledged operations stay pending and are re-sent, which
    /// is safe: a permanently failed sub-batch applied nothing (TG-SYNC-003) and
    /// re-applying an accepted LWW write is idempotent.
    #[tokio::test]
    async fn op_batch_transient_mid_fallback_emits_no_ack() {
        let keys = keys_in_one_partition(3);
        let fx =
            build_fold_fixture_shedding(deny_blocked_records(), None, Some(keys[2].clone())).await;
        let ops = vec![
            put_op("701", FOLD_MAP, &keys[0], blocked_fields()),
            put_op("702", FOLD_MAP, &keys[1], blocked_fields()),
            put_op("703", FOLD_MAP, &keys[2], allowed_fields("shed")),
        ];

        let msgs = decode_frames(&dispatch_batch_frames(&fx, ops).await);

        let named: BTreeSet<String> = rejections(&msgs)
            .into_iter()
            .map(|(op_id, _, _)| op_id)
            .collect();
        assert_eq!(
            named,
            id_set(&["701", "702"]),
            "the rejections settled before the transient failure are still delivered"
        );
        assert!(
            ack_payloads(&msgs).is_empty(),
            "no operation of this exchange may be acknowledged"
        );
    }

    /// Every rejection reaches the client ahead of the acknowledgement, and the
    /// acknowledgement never covers a refused operation (TG-SYNC-002).
    ///
    /// The ordering rests on FIFO delivery of the connection's outbound channel,
    /// so it is asserted on frame positions in that channel.
    #[tokio::test]
    async fn op_rejected_precedes_ack_and_ack_excludes_refused_op() {
        let fx = build_fold_fixture(deny_blocked_records(), None).await;
        let keys = keys_in_one_partition(3);
        let ops = vec![
            put_op("801", FOLD_MAP, &keys[0], allowed_fields("first")),
            put_op("802", FOLD_MAP, &keys[1], blocked_fields()),
            put_op("803", FOLD_MAP, &keys[2], allowed_fields("third")),
        ];

        let msgs = decode_frames(&dispatch_batch_frames(&fx, ops).await);

        let rejected_at: Vec<usize> = msgs
            .iter()
            .enumerate()
            .filter(|(_, msg)| matches!(msg, TopGunMessage::OpRejected(_)))
            .map(|(index, _)| index)
            .collect();
        let acked_at: Vec<usize> = msgs
            .iter()
            .enumerate()
            .filter(|(_, msg)| matches!(msg, TopGunMessage::OpAck(_)))
            .map(|(index, _)| index)
            .collect();
        assert_eq!(rejected_at.len(), 1);
        assert_eq!(acked_at.len(), 1);
        assert!(
            rejected_at[0] < acked_at[0],
            "OP_REJECTED must be queued before OP_ACK, got {rejected_at:?} then {acked_at:?}"
        );

        let ack = ack_payloads(&msgs)[0];
        assert!(
            !ack_coverage(ack, &["801", "802", "803"]).contains("802"),
            "the acknowledgement must not cover the refused operation"
        );
    }

    /// A refusal beside accepted operations none of whose ids is decimal still
    /// ends in a partial acknowledgement naming them (TG-SYNC-001 clause (b')).
    ///
    /// The client applies a partial acknowledgement by its `results` and never
    /// reads its `lastId` (TG-SYNC-004), so the spelling of the accepted ids must
    /// not decide whether they get a verdict; the `lastId` is then the last
    /// accepted id.
    #[tokio::test]
    async fn a_partial_ack_is_sent_when_no_accepted_id_is_decimal() {
        let fx = build_fold_fixture(deny_blocked_records(), None).await;
        let keys = keys_in_one_partition(2);
        let ops = vec![
            put_op("op-a", FOLD_MAP, &keys[0], allowed_fields("first")),
            put_op("op-b", FOLD_MAP, &keys[1], blocked_fields()),
        ];

        let msgs = decode_frames(&dispatch_batch_frames(&fx, ops).await);

        assert_eq!(
            rejections(&msgs),
            vec![("op-b".to_string(), Some(403), true)]
        );
        assert!(
            error_payloads(&msgs).is_empty(),
            "an attributed refusal is not also a batch error"
        );
        let rejected_at = msgs
            .iter()
            .position(|msg| matches!(msg, TopGunMessage::OpRejected(_)))
            .expect("the refusal is delivered");
        let acked_at: Vec<usize> = msgs
            .iter()
            .enumerate()
            .filter(|(_, msg)| matches!(msg, TopGunMessage::OpAck(_)))
            .map(|(index, _)| index)
            .collect();
        assert_eq!(
            acked_at.len(),
            1,
            "the accepted operation must be acknowledged once"
        );
        assert!(
            rejected_at < acked_at[0],
            "OP_REJECTED must be queued before OP_ACK"
        );

        let ack = ack_payloads(&msgs)[0];
        let named: Vec<(&str, bool)> = ack
            .results
            .as_ref()
            .expect("a partial ack names its acceptances")
            .iter()
            .map(|result| (result.op_id.as_str(), result.success))
            .collect();
        assert_eq!(named, vec![("op-a", true)]);
        assert_eq!(ack.last_id, "op-a", "lastId falls back to the accepted id");

        assert_eq!(fx.journalled_keys(), vec![keys[0].clone()]);
        assert!(fx.holds(FOLD_MAP, &keys[0]).await);
        assert!(!fx.holds(FOLD_MAP, &keys[1]).await);
    }

    /// A batch nobody refused anything in is acknowledged with the bytes of
    /// `lastId`, `achievedLevel` and the stamps of its writes, and nothing else
    /// (AC6, constraint C7).
    ///
    /// Byte equality against a hand-built acknowledgement, not a field-by-field
    /// comparison: an added-but-defaulted field is invisible to the latter and is
    /// exactly what would change the hot path's wire output. The stamps are
    /// minted by the server, so the expected frame takes them from the decoded
    /// one, after checking which operations they name.
    #[tokio::test]
    async fn uniformly_accepted_batch_ack_is_byte_identical() {
        let fx = build_fold_fixture(deny_blocked_records(), None).await;
        let keys = keys_in_one_partition(3);
        let ops = vec![
            put_op("901", FOLD_MAP, &keys[0], allowed_fields("first")),
            put_op("902", FOLD_MAP, &keys[1], allowed_fields("second")),
            put_op("903", FOLD_MAP, &keys[2], allowed_fields("third")),
        ];

        let frames = dispatch_batch_frames(&fx, ops).await;

        assert_eq!(frames.len(), 1, "the happy path emits exactly one frame");
        let stamps = ack_payloads(&decode_frames(&frames))[0]
            .stamps
            .clone()
            .expect("the writes' stamps");
        let stamped: Vec<&str> = stamps.iter().map(|s| s.op_id.as_str()).collect();
        assert_eq!(stamped, ["901", "902", "903"], "one stamp per write");
        let expected = TopGunMessage::OpAck(OpAckMessage {
            payload: OpAckPayload {
                last_id: "903".to_string(),
                achieved_level: Some(WriteConcern::APPLIED),
                results: None,
                stamps: Some(stamps),
                replay_stamps: None,
            },
        });
        assert_eq!(
            frames[0],
            rmp_serde::to_vec_named(&expected).expect("expected ack serializes"),
            "the uniformly accepted path must not change a single byte"
        );

        let msgs = decode_frames(&frames);
        assert!(rejections(&msgs).is_empty());
        assert!(ack_payloads(&msgs)[0].results.is_none(), "no results field");
    }

    /// A replayed op's cover stamp (TG-LIVE-008 (c)) reaches the WebSocket
    /// `OP_ACK` in `replayStamps`, not in `stamps`: through the aggregated
    /// acknowledgement, and through the partial one when another op of the
    /// batch is refused permanently.
    #[tokio::test]
    async fn tg_live_008_a_replay_ack_carries_replay_stamps_through_the_fold() {
        let fx = build_fold_fixture(deny_blocked_records(), None).await;
        let keys = keys_in_one_partition(2);
        let replayed = ClientOp {
            op_origin: Some(
                OpOrigin::from_hex("0123456789abcdef0123456789abcdef").expect("an origin"),
            ),
            ..put_op("901", FOLD_MAP, &keys[0], allowed_fields("first"))
        };
        let first = decode_frames(&dispatch_batch_frames(&fx, vec![replayed.clone()]).await);
        assert!(
            ack_payloads(&first)[0].stamps.is_some(),
            "the first copy is applied and stamped"
        );

        let replay_ids = |ack: &OpAckPayload| -> Vec<String> {
            ack.replay_stamps
                .iter()
                .flatten()
                .map(|s| s.op_id.clone())
                .collect()
        };
        let aggregated = decode_frames(&dispatch_batch_frames(&fx, vec![replayed.clone()]).await);
        let ack = ack_payloads(&aggregated)[0];
        assert!(ack.results.is_none(), "the aggregated acknowledgement");
        assert_eq!(replay_ids(ack), ["901"], "{ack:?}");
        assert_eq!(ack.stamps, None, "a replay has no record stamp");

        let blocked = put_op("902", FOLD_MAP, &keys[1], blocked_fields());
        let partial = decode_frames(&dispatch_batch_frames(&fx, vec![replayed, blocked]).await);
        assert_eq!(rejections(&partial).len(), 1, "902 is refused");
        let ack = ack_payloads(&partial)[0];
        assert!(ack.results.is_some(), "the partial acknowledgement");
        assert_eq!(replay_ids(ack), ["901"], "{ack:?}");
        assert_eq!(ack.stamps, None, "a replay has no record stamp");
    }

    /// A second connection subscribed to `map_names`, as a reader of their
    /// `SERVER_EVENT`s.
    fn subscribe_reader(
        fx: &FoldFixture,
        map_names: &[&str],
    ) -> (Arc<ConnectionHandle>, mpsc::Receiver<OutboundMessage>) {
        let (reader, rx) = fx
            .connection_registry
            .register(ConnectionKind::Client, &ConnectionConfig::default());
        for map_name in map_names {
            fx.query_registry.register(QuerySubscription {
                query_id: format!("reader-{map_name}"),
                connection_id: reader.id,
                map_name: (*map_name).to_string(),
                query: Query::default(),
                live_window: Arc::new(LiveWindow::new(vec![], None)),
                fields: None,
                delta_buffer: Arc::new(DeltaBuffer::new(64)),
            });
        }
        (reader, rx)
    }

    /// The record stamps of the PUT events the reader has received, by key,
    /// once every fan-out enqueued so far was delivered.
    async fn put_event_stamps(
        fx: &FoldFixture,
        rx: &mut mpsc::Receiver<OutboundMessage>,
    ) -> HashMap<String, Timestamp> {
        fx.query_registry.fence_lanes().await;
        let mut stamps = HashMap::new();
        while let Ok(frame) = rx.try_recv() {
            let Some(bytes) = frame.payload() else {
                continue;
            };
            if let Ok(TopGunMessage::ServerEvent { payload }) = rmp_serde::from_slice(bytes) {
                if let Some(record) = payload.record {
                    stamps.insert(payload.key, record.timestamp);
                }
            }
        }
        stamps
    }

    /// A key whose partition is not `partition_id`.
    fn key_outside_partition(partition_id: u32) -> String {
        (0..100_000_u32)
            .map(|i| format!("stamp-key-{i}"))
            .find(|key| hash_to_partition(key) != partition_id)
            .expect("some key hashes elsewhere")
    }

    /// The `(millis, counter, node_id)` of the entry for `op_id`.
    fn stamp_for(stamps: &[OpStamp], op_id: &str) -> (u64, u32, String) {
        let entries: Vec<&OpStamp> = stamps.iter().filter(|s| s.op_id == op_id).collect();
        assert_eq!(entries.len(), 1, "one entry for {op_id}: {stamps:?}");
        (
            entries[0].millis,
            entries[0].counter,
            entries[0].node_id.clone(),
        )
    }

    fn triple(ts: &Timestamp) -> (u64, u32, String) {
        (ts.millis, ts.counter, ts.node_id.clone())
    }

    /// An `OR_ADD` of tag `tag-{op_id}` to key `t` of map `tags`.
    fn or_add_op(op_id: &str) -> ClientOp {
        ClientOp {
            id: Some(op_id.to_string()),
            map_name: "tags".to_string(),
            key: "t".to_string(),
            or_record: Some(Some(topgun_core::ORMapRecord {
                value: rmpv::Value::String("x".into()),
                timestamp: Timestamp {
                    millis: 1_700_000_000_000,
                    counter: 1,
                    node_id: "fold-test-node".to_string(),
                },
                tag: format!("tag-{op_id}"),
                ttl_ms: None,
            })),
            ..Default::default()
        }
    }

    /// An aggregated acknowledgement names, for each LWW write of the batch,
    /// the stamp a subscriber receives for that write — the one minted under
    /// the key's writer, stored and broadcast — across sub-batches of
    /// different partitions; an OR op of the batch has no entry.
    #[tokio::test]
    async fn the_aggregated_ack_names_the_stamp_each_lww_write_was_broadcast_with() {
        let fx = build_fold_fixture(Vec::new(), None).await;
        let (_reader, mut reader_rx) = subscribe_reader(&fx, &[FOLD_MAP, "tags"]);
        let first = "stamp-first".to_string();
        let second = key_outside_partition(hash_to_partition(&first));
        let ops = vec![
            put_op("1", FOLD_MAP, &first, allowed_fields("first")),
            or_add_op("2"),
            put_op("3", FOLD_MAP, &second, allowed_fields("second")),
        ];

        let msgs = decode_frames(&dispatch_batch_frames(&fx, ops).await);

        assert!(rejections(&msgs).is_empty(), "nothing refused: {msgs:?}");
        let acks = ack_payloads(&msgs);
        assert_eq!(acks.len(), 1);
        assert!(acks[0].results.is_none(), "the aggregated ack");
        let stamps = acks[0].stamps.clone().expect("the LWW writes' stamps");
        assert_eq!(stamps.len(), 2, "two LWW writes, no OR entry: {stamps:?}");
        let events = put_event_stamps(&fx, &mut reader_rx).await;
        for (op_id, key) in [("1", &first), ("3", &second)] {
            let event = events.get(key).expect("the reader got the write's event");
            assert_eq!(
                stamp_for(&stamps, op_id),
                triple(event),
                "op {op_id}: the ack's stamp is the broadcast one"
            );
        }
    }

    /// An op applied once and sent again in a later batch (TG-SYNC-005) is
    /// acknowledged without an entry: it was not applied again, so nothing was
    /// minted for it.
    #[tokio::test]
    async fn a_replayed_op_is_acked_with_no_stamp() {
        let fx = build_fold_fixture(Vec::new(), None).await;
        let origin = OpOrigin::from_hex(&format!("{:032x}", 7)).expect("a valid origin");
        let with_origin = |mut op: ClientOp| {
            op.op_origin = Some(origin);
            op
        };
        let first = with_origin(put_op("21", FOLD_MAP, "replayed", allowed_fields("a")));

        let msgs = decode_frames(&dispatch_batch_frames(&fx, vec![first.clone()]).await);
        let stamps = ack_payloads(&msgs)[0].stamps.clone().expect("first apply");
        let stored = fx.stored_stamp(FOLD_MAP, "replayed").await.expect("stored");
        assert_eq!(stamp_for(&stamps, "21"), triple(&stored));

        let fresh = with_origin(put_op("22", FOLD_MAP, "fresh", allowed_fields("b")));
        let msgs = decode_frames(&dispatch_batch_frames(&fx, vec![first, fresh]).await);
        let acks = ack_payloads(&msgs);
        assert_eq!(acks.len(), 1);
        assert_eq!(acks[0].last_id, "22");
        let stamps = acks[0].stamps.clone().expect("the fresh op's stamp");
        let ids: Vec<&str> = stamps.iter().map(|s| s.op_id.as_str()).collect();
        assert_eq!(ids, ["22"], "no entry for the replay");
        assert_eq!(
            fx.stored_stamp(FOLD_MAP, "replayed").await,
            Some(stored),
            "the replay changed nothing"
        );
    }

    /// A partial acknowledgement carries entries for the accepted operations
    /// only — one accepted by the optimistic pass, one by its singleton
    /// re-dispatch — each the stamp its key is stored under, and none for the
    /// refused one.
    #[tokio::test]
    async fn a_partial_ack_names_stamps_of_accepted_ops_only() {
        let fx = build_fold_fixture(deny_blocked_records(), None).await;
        let shared = keys_in_one_partition(2);
        let alone = key_outside_partition(hash_to_partition(&shared[0]));
        let ops = vec![
            put_op("31", FOLD_MAP, &alone, allowed_fields("alone")),
            put_op("32", FOLD_MAP, &shared[0], blocked_fields()),
            put_op("33", FOLD_MAP, &shared[1], allowed_fields("singleton")),
        ];

        let msgs = decode_frames(&dispatch_batch_frames(&fx, ops).await);

        assert_eq!(rejections(&msgs).len(), 1);
        let acks = ack_payloads(&msgs);
        assert_eq!(acks.len(), 1);
        assert!(acks[0].results.is_some(), "the partial ack");
        let stamps = acks[0].stamps.clone().expect("the accepted ops' stamps");
        assert_eq!(stamps.len(), 2, "no entry for the refused op: {stamps:?}");
        for (op_id, key) in [("31", &alone), ("33", &shared[1])] {
            let stored = fx.stored_stamp(FOLD_MAP, key).await.expect("stored");
            assert_eq!(stamp_for(&stamps, op_id), triple(&stored), "op {op_id}");
        }
    }

    /// A single `CLIENT_OP` is acknowledged on the wire with the stamp its
    /// record was stored under; a single OR op with none.
    #[tokio::test]
    async fn a_single_client_op_ack_names_its_stored_stamp_on_the_wire() {
        let fx = build_fold_fixture(Vec::new(), None).await;

        let msgs = decode_frames(
            &top_level_frames(
                &fx,
                client_op_message(put_op("41", FOLD_MAP, "single", allowed_fields("a"))),
            )
            .await,
        );
        let acks = ack_payloads(&msgs);
        assert_eq!(acks.len(), 1, "one ack: {msgs:?}");
        let stamps = acks[0].stamps.clone().expect("the PUT's stamp");
        assert_eq!(stamps.len(), 1);
        let stored = fx.stored_stamp(FOLD_MAP, "single").await.expect("stored");
        assert_eq!(stamp_for(&stamps, "41"), triple(&stored));

        let msgs = decode_frames(&top_level_frames(&fx, client_op_message(or_add_op("42"))).await);
        let acks = ack_payloads(&msgs);
        assert_eq!(acks.len(), 1, "one ack: {msgs:?}");
        assert_eq!(acks[0].stamps, None, "an OR op has no entry");
    }

    /// An OR op on `key` of [`FOLD_MAP`], of tag `tag-{key}`: its add, or its
    /// remove.
    fn or_op(op_id: &str, key: &str, add: bool) -> ClientOp {
        let tag = format!("tag-{key}");
        let mut op = or_add_op(op_id);
        op.map_name = FOLD_MAP.to_string();
        op.key = key.to_string();
        if add {
            if let Some(Some(record)) = &mut op.or_record {
                record.tag = tag;
            }
        } else {
            op.or_record = None;
            op.or_tag = Some(Some(tag));
        }
        op
    }

    /// One word per frame: `rejected 1`, `removed tag-k`, `ack 3`, `error 429`.
    fn frame_words(msgs: &[TopGunMessage]) -> Vec<String> {
        msgs.iter()
            .map(|msg| match msg {
                TopGunMessage::OpRejected(r) => format!("rejected {}", r.payload.op_id),
                TopGunMessage::ServerEvent { payload }
                    if payload.event_type == ServerEventType::OR_REMOVE =>
                {
                    format!("removed {}", payload.or_tag.as_deref().unwrap_or("?"))
                }
                TopGunMessage::OpAck(ack) => format!("ack {}", ack.payload.last_id),
                TopGunMessage::Error { payload } => format!("error {}", payload.code),
                other => format!("{other:?}"),
            })
            .collect()
    }

    /// The removes of adds the server accepted and did not store (TG-OR-009
    /// (e)) reach the sender ahead of the ack that covers the adds, from every
    /// place that reads a CRDT answer: the first pass of the fold, its repeat
    /// one by one, and a single `CLIENT_OP`. A transient error beside them
    /// takes the ack away and not the events.
    #[tokio::test]
    async fn removed_tags_precede_the_ack_of_their_batch() {
        let pools = keys_in_partitions(3, 2);
        let (a, b, c) = (&pools[0][0], &pools[1][0], &pools[2][0]);
        let removed = |key: &str| format!("removed tag-{key}");
        // Both tags are tombstones before their adds arrive.
        let fixture = |shed: Option<String>| async {
            // An OR add shows no record, so a deny on a record field would refuse
            // the adds too if it covered their keys (TG-AUTHZ-003).
            let mut policies = deny_blocked_records();
            policies[1].key_pattern = Some(pools[0][1].clone());
            let fx = build_fold_fixture_shedding(policies, None, shed).await;
            let ops = vec![or_op("1", a, false), or_op("2", b, false)];
            let msgs = decode_frames(&dispatch_batch_frames(&fx, ops).await);
            assert_eq!(frame_words(&msgs), ["ack 2"], "fixture");
            fx
        };
        let sorted = |words: &[String]| {
            let mut words = words.to_vec();
            words.sort();
            words
        };
        let both = sorted(&[removed(a), removed(b)]);

        let fx = fixture(None).await;
        let ops = vec![
            or_op("11", a, true),
            or_op("12", b, true),
            put_op("13", FOLD_MAP, c, allowed_fields("kept")),
        ];
        let words = frame_words(&decode_frames(&dispatch_batch_frames(&fx, ops).await));
        assert_eq!(words.len(), 3, "accepted as a whole: {words:?}");
        assert_eq!(sorted(&words[..2]), both, "accepted as a whole");
        assert_eq!(words[2], "ack 13", "accepted as a whole");

        // The refused op shares the partition of `a`, so that sub-batch is
        // repeated one by one while the one of `b` is answered at once.
        let fx = fixture(None).await;
        let ops = vec![
            or_op("21", a, true),
            put_op("22", FOLD_MAP, &pools[0][1], blocked_fields()),
            or_op("23", b, true),
        ];
        let words = frame_words(&decode_frames(&dispatch_batch_frames(&fx, ops).await));
        assert_eq!(words.len(), 4, "with a refused op: {words:?}");
        assert_eq!(words[0], "rejected 22", "with a refused op");
        assert_eq!(sorted(&words[1..3]), both, "with a refused op");
        assert_eq!(words[3], "ack 23", "with a refused op");

        let fx = fixture(Some(c.clone())).await;
        let ops = vec![
            or_op("31", a, true),
            or_op("32", b, true),
            put_op("33", FOLD_MAP, c, allowed_fields("shed")),
        ];
        let words = frame_words(&decode_frames(&dispatch_batch_frames(&fx, ops).await));
        assert_eq!(words.len(), 3, "beside a transient error: {words:?}");
        assert_eq!(sorted(&words[..2]), both, "beside a transient error");
        assert_eq!(words[2], "error 429", "beside a transient error");

        let fx = fixture(None).await;
        let single = client_op_message(or_op("41", a, true));
        let words = frame_words(&decode_frames(&top_level_frames(&fx, single).await));
        assert_eq!(words, [removed(a), "ack 41".to_string()], "a CLIENT_OP");
    }

    /// A transient sub-batch failure is reported as the retryable `ERROR` frame,
    /// is never presented as a refusal, and does not enter the fallback at all.
    ///
    /// "No fallback" is asserted mechanically: the service is called exactly once
    /// — the batch pass — where a fallback would have called it once per
    /// operation. `Overloaded` is transient, so retrying is the correct client
    /// response and retiring any of these operations would be wrong.
    #[tokio::test]
    async fn transient_subbatch_yields_429_error_and_no_fallback() {
        let keys = keys_in_one_partition(3);
        let fx = build_fold_fixture_shedding(Vec::new(), None, Some(keys[1].clone())).await;
        let ops = vec![
            put_op("1001", FOLD_MAP, &keys[0], allowed_fields("first")),
            put_op("1002", FOLD_MAP, &keys[1], allowed_fields("shed")),
            put_op("1003", FOLD_MAP, &keys[2], allowed_fields("third")),
        ];

        let msgs = decode_frames(&dispatch_batch_frames(&fx, ops).await);

        let errors = error_payloads(&msgs);
        assert_eq!(
            errors.len(),
            1,
            "one batch-level error, not one per operation"
        );
        assert_eq!(errors[0].code, 429);
        assert!(
            rejections(&msgs).is_empty(),
            "a transient failure is never a refusal"
        );
        assert!(
            ack_payloads(&msgs).is_empty(),
            "nothing may be acknowledged for a sub-batch that failed"
        );
        assert_eq!(
            fx.service_calls.load(Ordering::Relaxed),
            1,
            "a transient sub-batch failure must not be re-dispatched per operation"
        );
    }

    /// `Unauthorized` is classified transient, so a sub-batch that fails with it
    /// is reported as the retryable 401 `ERROR` frame — never as a refusal, and
    /// never acknowledged.
    ///
    /// This is the third assertion of the per-op verdict contract: the two
    /// permanent-refusal paths are proven elsewhere, and this is the case that
    /// says an auth failure is NOT one of them. "No fallback" is asserted the
    /// same way its `Overloaded` twin asserts it — the service is called exactly
    /// once, where a fallback would have called it once per operation — because
    /// a fallback here would re-dispatch operations the server never refused and
    /// hand each one a permanent verdict it has not earned.
    #[tokio::test]
    async fn unauthorized_subbatch_yields_401_error_and_no_rejection() {
        let keys = keys_in_one_partition(3);
        let fx = build_fold_fixture_staging(
            Vec::new(),
            None,
            Some(keys[1].clone()),
            StagedFailure::Unauthorized,
        )
        .await;
        let ops = vec![
            put_op("1201", FOLD_MAP, &keys[0], allowed_fields("first")),
            put_op("1202", FOLD_MAP, &keys[1], allowed_fields("unauthorized")),
            put_op("1203", FOLD_MAP, &keys[2], allowed_fields("third")),
        ];

        let msgs = decode_frames(&dispatch_batch_frames(&fx, ops).await);

        let errors = error_payloads(&msgs);
        assert_eq!(
            errors.len(),
            1,
            "one batch-level error, not one per operation"
        );
        assert_eq!(errors[0].code, 401);
        assert!(
            rejections(&msgs).is_empty(),
            "an auth failure is not a per-operation refusal"
        );
        assert!(
            ack_payloads(&msgs).is_empty(),
            "nothing may be acknowledged for a sub-batch that failed"
        );
        assert_eq!(
            fx.service_calls.load(Ordering::Relaxed),
            1,
            "an Unauthorized sub-batch must not be re-dispatched per operation"
        );
    }

    /// A transient failure raised by the THIRD singleton of a fallback yields the
    /// 429 `ERROR` frame with no acknowledgement, behind the rejections the
    /// earlier singletons already settled.
    ///
    /// This is the server-side half of the clause (c) test above and must not
    /// drift from it: both establish "no operation was marked synced" the same
    /// way, by asserting no acknowledgement is sent at all.
    #[tokio::test]
    async fn transient_mid_fallback_yields_429_after_earlier_rejections() {
        let keys = keys_in_one_partition(3);
        let fx =
            build_fold_fixture_shedding(deny_blocked_records(), None, Some(keys[2].clone())).await;
        let ops = vec![
            put_op("1101", FOLD_MAP, &keys[0], blocked_fields()),
            put_op("1102", FOLD_MAP, &keys[1], blocked_fields()),
            put_op("1103", FOLD_MAP, &keys[2], allowed_fields("shed")),
        ];

        let msgs = decode_frames(&dispatch_batch_frames(&fx, ops).await);

        let error_at = msgs
            .iter()
            .position(|msg| matches!(msg, TopGunMessage::Error { .. }))
            .expect("the transient failure is reported as an ERROR frame");
        let TopGunMessage::Error { payload } = &msgs[error_at] else {
            unreachable!("position matched an ERROR frame")
        };
        assert_eq!(payload.code, 429);

        let last_rejection = msgs
            .iter()
            .rposition(|msg| matches!(msg, TopGunMessage::OpRejected(_)))
            .expect("the earlier singletons were refused");
        assert!(
            last_rejection < error_at,
            "rejections already settled must precede the ERROR frame"
        );
        assert_eq!(rejections(&msgs).len(), 2);
        assert!(
            ack_payloads(&msgs).is_empty(),
            "no ack at all, even though nothing before the transient was accepted"
        );
    }

    // -----------------------------------------------------------------------
    // No frame where there is no client operation to give a verdict on
    // -----------------------------------------------------------------------

    /// Closes the channel and decodes every frame queued on it, in wire order.
    async fn queued_messages(
        tx: mpsc::Sender<OutboundMessage>,
        mut rx: mpsc::Receiver<OutboundMessage>,
    ) -> Vec<TopGunMessage> {
        // The drain below ends only once every sender is gone.
        drop(tx);
        let mut frames = Vec::new();
        while let Some(outbound) = rx.recv().await {
            let Some(bytes) = outbound.payload() else {
                panic!("the exchange must not close the connection: {outbound:?}")
            };
            frames.push(bytes.to_vec());
        }
        decode_frames(&frames)
    }

    /// An `OP_BATCH` with no operations is answered with no frame.
    ///
    /// An acknowledgement here would name no operation, so it would match no
    /// batch the client sent and carry no verdict (TG-SYNC-004).
    #[tokio::test]
    async fn empty_op_batch_emits_no_frame() {
        let fx = build_fold_fixture(Vec::new(), None).await;

        let msgs = decode_frames(&dispatch_batch_frames(&fx, Vec::new()).await);

        assert!(
            msgs.is_empty(),
            "an empty op batch has no operation to give a verdict on, got {msgs:?}"
        );
    }

    /// An empty `OP_BATCH` carried inside a `BATCH` envelope is answered with
    /// no frame either, and never reaches the domain service.
    ///
    /// An inner message takes the entry a top-level one takes, so the empty
    /// batch stops at the same branch: nothing is dispatched and nothing is
    /// sent. Silence alone would also be what a dropped inner batch looks like,
    /// so the same envelope carries a second, non-empty batch that has to be
    /// dispatched and acknowledged.
    #[tokio::test]
    async fn nested_empty_op_batch_emits_no_frame() {
        let fx = build_fold_fixture(Vec::new(), None).await;
        let control_key = "nested-control-key";
        let control_id = "1601";
        let empty = op_batch_message(Vec::new());
        let control = op_batch_message(vec![put_op(
            control_id,
            FOLD_MAP,
            control_key,
            allowed_fields("control"),
        )]);

        let msgs = decode_frames(&enveloped_frames(&fx, &[empty, control]).await);

        let received = fx.received.lock().clone();
        let calls_for_the_empty_batch = received.iter().filter(|(_, ops)| *ops == 0).count();
        let control_acks = ack_payloads(&msgs)
            .iter()
            .filter(|ack| ack.last_id == control_id)
            .count();
        let control_dispatched = received.contains(&(Some(hash_to_partition(control_key)), 1));
        assert_eq!(
            (
                calls_for_the_empty_batch,
                msgs.len() - control_acks,
                control_dispatched,
                control_acks == 1,
            ),
            (0, 0, true, true),
            "(service calls for the empty batch, frames other than the control's \
             acknowledgement, control batch dispatched, control batch acknowledged); \
             received: {received:?}, frames: {msgs:?}"
        );
    }

    /// The bare acknowledgement response is mapped to no frame.
    ///
    /// It carries only the server's call id — a counter shared by every
    /// connection and message kind. Put on the wire as `lastId`, a client takes
    /// it for one of its own operation ids and deletes every pending write at or
    /// below it.
    #[tokio::test]
    async fn ack_response_variant_emits_no_frame() {
        let (tx, rx) = mpsc::channel(8);

        let sent = send_operation_response(OperationResponse::Ack { call_id: 7 }, &tx).await;
        assert!(sent.is_ok(), "{sent:?}");
        let msgs = queued_messages(tx, rx).await;

        assert!(
            msgs.is_empty(),
            "a call id is not a client operation id and must not reach the wire, got {msgs:?}"
        );
    }

    // -----------------------------------------------------------------------
    // A message inside a `BATCH` envelope is handled like the same message sent
    // on its own
    // -----------------------------------------------------------------------

    /// Wraps `ops` as the `OP_BATCH` message a client sends, with the write
    /// concern and timeout the other transport tests use.
    fn op_batch_message(ops: Vec<ClientOp>) -> TopGunMessage {
        TopGunMessage::OpBatch(OpBatchMessage {
            payload: OpBatchPayload {
                ops,
                write_concern: Some(WriteConcern::APPLIED),
                timeout: Some(5_000),
                op_origin_floors: None,
            },
        })
    }

    /// Wraps one write as the `CLIENT_OP` message a client sends.
    fn client_op_message(op: ClientOp) -> TopGunMessage {
        TopGunMessage::ClientOp(topgun_core::messages::sync::ClientOpMessage { payload: op })
    }

    /// Drains a channel whose handler has returned, as raw frames in wire order.
    ///
    /// Every caller awaits its handler to completion first, so an empty result
    /// is read from a closed channel and never from a wait that ran out.
    async fn queued_frames(
        tx: mpsc::Sender<OutboundMessage>,
        mut rx: mpsc::Receiver<OutboundMessage>,
    ) -> Vec<Vec<u8>> {
        drop(tx);
        let mut frames = Vec::new();
        while let Some(outbound) = rx.recv().await {
            let Some(bytes) = outbound.payload() else {
                panic!("the exchange must not close the connection: {outbound:?}")
            };
            frames.push(bytes.to_vec());
        }
        frames
    }

    /// Hands `msg` to the entry a frame that is not an envelope takes, and
    /// returns the frames it queued.
    async fn top_level_frames(fx: &FoldFixture, msg: TopGunMessage) -> Vec<Vec<u8>> {
        top_level_frames_as(fx, fold_principal(), msg).await
    }

    /// [`top_level_frames`] for a connection authenticated as `principal`.
    async fn top_level_frames_as(
        fx: &FoldFixture,
        principal: Principal,
        msg: TopGunMessage,
    ) -> Vec<Vec<u8>> {
        let (tx, rx) = mpsc::channel(64);
        dispatch_one_message(
            msg,
            &FrameConnection::test(fx.conn_id, &tx),
            Some(principal),
            &fx.classify_svc,
            &fx.dispatcher,
            None,
        )
        .await;
        queued_frames(tx, rx).await
    }

    /// Packs `inner` into one `BATCH` envelope, hands it to the envelope's entry
    /// and returns the frames it queued.
    async fn enveloped_frames(fx: &FoldFixture, inner: &[TopGunMessage]) -> Vec<Vec<u8>> {
        enveloped_frames_as(fx, fold_principal(), inner).await
    }

    /// [`enveloped_frames`] for a connection authenticated as `principal`.
    async fn enveloped_frames_as(
        fx: &FoldFixture,
        principal: Principal,
        inner: &[TopGunMessage],
    ) -> Vec<Vec<u8>> {
        let mut data = Vec::new();
        for msg in inner {
            let bytes = rmp_serde::to_vec_named(msg).expect("inner message serializes");
            data.extend_from_slice(&frame_inner_item(&bytes));
        }
        let batch = BatchMessage {
            count: u32::try_from(inner.len()).expect("inner item count fits in u32"),
            data,
        };
        let (tx, rx) = mpsc::channel(64);
        dispatch_envelope(
            UnpackedEnvelope::unpack(&batch.data),
            &FrameConnection::test(fx.conn_id, &tx),
            Some(principal),
            &fx.classify_svc,
            &fx.dispatcher,
            None,
        )
        .await;
        queued_frames(tx, rx).await
    }

    /// Two keys that hash to two different partitions.
    fn keys_in_two_partitions() -> (String, String) {
        let first = "envelope-key-0".to_string();
        let first_partition = hash_to_partition(&first);
        for i in 1..100_000_u32 {
            let key = format!("envelope-key-{i}");
            if hash_to_partition(&key) != first_partition {
                return (first, key);
            }
        }
        panic!("every candidate key hashed to partition {first_partition}");
    }

    /// One label per frame: the code of an `ERROR` frame, and the whole message
    /// for anything else — so a frame list that should be a single back-off
    /// error reads as `["429"]` and an unexpected frame shows what it was.
    fn error_codes(frames: &[Vec<u8>]) -> Vec<String> {
        decode_frames(frames)
            .iter()
            .map(|msg| match msg {
                TopGunMessage::Error { payload } => payload.code.to_string(),
                other => format!("{other:?}"),
            })
            .collect()
    }

    /// A query service whose operations never finish, so the operation timeout
    /// ends every one of them.
    #[derive(Clone)]
    struct NeverFinishes;

    impl tower::Service<Operation> for NeverFinishes {
        type Response = OperationResponse;
        type Error = OperationError;
        type Future = std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<OperationResponse, OperationError>> + Send>,
        >;

        fn poll_ready(
            &mut self,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn call(&mut self, _op: Operation) -> Self::Future {
            Box::pin(std::future::pending())
        }
    }

    /// Sends a live and then a one-shot `QUERY_SUB` to a query service that
    /// never finishes and returns the frames they were answered with.
    async fn live_and_one_shot_subscribe_frames(server_config: ServerConfig) -> Vec<TopGunMessage> {
        let subscribe = |query_id: &str, snapshot_only: bool| {
            TopGunMessage::QuerySub(topgun_core::messages::QuerySubMessage {
                payload: topgun_core::messages::QuerySubPayload {
                    query_id: query_id.to_string(),
                    map_name: "m".to_string(),
                    snapshot_only,
                    ..Default::default()
                },
            })
        };
        frames_of_a_service_that_never_finishes(
            service_names::QUERY,
            server_config,
            [subscribe("live", false), subscribe("once", true)],
        )
        .await
    }

    /// Sends `messages` one after another through `dispatch_one_message` to a
    /// service `name` that never finishes, under `server_config`, and returns
    /// the frames they were answered with.
    async fn frames_of_a_service_that_never_finishes<const N: usize>(
        name: &'static str,
        server_config: ServerConfig,
        messages: [TopGunMessage; N],
    ) -> Vec<TopGunMessage> {
        let server_config = Arc::new(server_config);
        let dispatch_config = DispatchConfig {
            worker_count: 1,
            channel_buffer_size: 8,
        };
        let dispatcher = Arc::new(PartitionDispatcher::new(&dispatch_config, || {
            let mut router = OperationRouter::new();
            router.register(name, NeverFinishes);
            build_operation_pipeline(router, &server_config, None)
        }));
        let hlc = Arc::new(parking_lot::Mutex::new(HLC::new(
            "timeout-test-node".to_string(),
            Box::new(SystemClock),
        )));
        let classify_svc = OperationService::new(hlc, Arc::clone(&server_config));

        let (tx, rx) = mpsc::channel(8);
        for msg in messages {
            dispatch_one_message(
                msg,
                &FrameConnection::test(ConnectionId(1), &tx),
                Some(fold_principal()),
                &classify_svc,
                &dispatcher,
                None,
            )
            .await;
        }
        decode_frames(&queued_frames(tx, rx).await)
    }

    /// Whether `frames` begin with an empty snapshot and then the overflow
    /// answer, both for the query `live`.
    fn starts_with_live_empty_snapshot_then_overflow(frames: &[TopGunMessage]) -> bool {
        matches!(frames, [TopGunMessage::QueryResp(snapshot), TopGunMessage::QueryResp(resp), ..]
            if snapshot.payload.query_id == "live"
                && snapshot.payload.code.is_none()
                && snapshot.payload.error.is_none()
                && snapshot.payload.results.is_empty()
                && resp.payload.query_id == "live"
                && resp.payload.code.as_deref() == Some(QUERY_SNAPSHOT_OVERFLOW)
                && resp.payload.results.is_empty())
    }

    /// A live subscribe whose handler the operation timeout ends before it sent
    /// its snapshot is answered with an empty snapshot and then
    /// `QUERY_SNAPSHOT_OVERFLOW`, on which the client resubscribes, instead of
    /// nothing, which leaves the client waiting for the snapshot for ever
    /// (TG-LIVE-001). The overflow comes second because a client holds one
    /// that precedes its snapshot. A one-shot query is not resubscribed: it gets
    /// `QUERY_FAILED` (TG-LIVE-006).
    #[tokio::test]
    async fn a_live_subscribe_ended_by_the_operation_timeout_is_answered_with_an_overflow() {
        let frames = live_and_one_shot_subscribe_frames(ServerConfig {
            default_operation_timeout_ms: 50,
            ..ServerConfig::default()
        })
        .await;

        assert!(
            frames.len() == 3
                && starts_with_live_empty_snapshot_then_overflow(&frames)
                && is_query_failed(&frames[2], "once"),
            "an empty snapshot, then the overflow, for the live subscribe, then QUERY_FAILED \
             for the one-shot one: {frames:?}"
        );
    }

    /// Whether `frame` is the `QUERY_FAILED` answer of `query_id`, whose text
    /// names the error's kind only.
    fn is_query_failed(frame: &TopGunMessage, query_id: &str) -> bool {
        matches!(frame, TopGunMessage::QueryResp(resp)
        if resp.payload.query_id == query_id
            && resp.payload.code.as_deref() == Some(QUERY_FAILED)
            && resp.payload.results.is_empty()
            && resp.payload.error.as_deref().is_some_and(|e| {
                e.starts_with("the query could not be served: ")
            }))
    }

    /// The four searches a client can ask for, each under the id `{id}-{n}`.
    fn searches(id: &str) -> [TopGunMessage; 4] {
        use topgun_core::messages::{
            HybridSearchPayload, HybridSearchSubPayload, SearchMethod, SearchPayload,
            SearchSubPayload,
        };
        [
            TopGunMessage::Search {
                payload: SearchPayload {
                    request_id: format!("{id}-0"),
                    map_name: "m".to_string(),
                    query: "q".to_string(),
                    options: None,
                },
            },
            TopGunMessage::SearchSub {
                payload: SearchSubPayload {
                    subscription_id: format!("{id}-1"),
                    map_name: "m".to_string(),
                    query: "q".to_string(),
                    options: None,
                },
            },
            TopGunMessage::HybridSearch {
                payload: HybridSearchPayload {
                    request_id: format!("{id}-2"),
                    map_name: "m".to_string(),
                    query_text: "q".to_string(),
                    methods: vec![SearchMethod::FullText],
                    k: 10,
                    query_vector: None,
                    predicate: None,
                    include_value: None,
                    min_score: None,
                },
            },
            TopGunMessage::HybridSearchSub {
                payload: HybridSearchSubPayload {
                    subscription_id: format!("{id}-3"),
                    map_name: "m".to_string(),
                    query_text: "q".to_string(),
                    methods: vec![SearchMethod::FullText],
                    k: 10,
                    query_vector: None,
                    predicate: None,
                    include_value: None,
                    min_score: None,
                },
            },
        ]
    }

    /// The id and the error of a search's error answer without results, and
    /// whether it is a hybrid search's. Any other frame reads as itself.
    fn search_failure(frame: &TopGunMessage) -> Result<(bool, String, String), String> {
        match frame {
            TopGunMessage::SearchResp { payload } if payload.results.is_empty() => Ok((
                false,
                payload.request_id.clone(),
                payload.error.clone().unwrap_or_default(),
            )),
            TopGunMessage::HybridSearchResp { payload } if payload.results.is_empty() => Ok((
                true,
                payload.request_id.clone(),
                payload.error.clone().unwrap_or_default(),
            )),
            other => Err(format!("{other:?}")),
        }
    }

    /// What each of [`searches`] is answered with when it fails with `error`.
    fn search_failures(id: &str, error: &str) -> Vec<Result<(bool, String, String), String>> {
        (0..4)
            .map(|n| Ok((n >= 2, format!("{id}-{n}"), error.to_string())))
            .collect()
    }

    /// TG-SRCH-001: a search that is shed or ended by the operation timeout,
    /// one-shot or live, text or hybrid, gets exactly one frame: the error
    /// answer of its kind under its own id, with a fixed text. The answer to a
    /// shed one replaces the 429, which names no request.
    #[tokio::test]
    async fn a_failed_search_is_answered_once_under_its_own_id() {
        for (kind, config) in [
            (
                "overloaded",
                ServerConfig {
                    max_concurrent_operations: 0,
                    ..ServerConfig::default()
                },
            ),
            (
                "timeout",
                ServerConfig {
                    default_operation_timeout_ms: 50,
                    ..ServerConfig::default()
                },
            ),
        ] {
            let frames = frames_of_a_service_that_never_finishes(
                service_names::SEARCH,
                config,
                searches(kind),
            )
            .await;
            let answers: Vec<_> = frames.iter().map(search_failure).collect();
            assert_eq!(
                answers,
                search_failures(kind, &format!("the search could not be served: {kind}")),
            );
        }
    }

    /// A shed live subscribe gets the same answer as a timed-out one, where a
    /// generic back-off `ERROR` would reach no query of the client
    /// (TG-LIVE-001); a shed one-shot query gets `QUERY_FAILED`, which its
    /// client routes to the query (TG-LIVE-006).
    #[tokio::test]
    async fn a_shed_live_subscribe_is_answered_with_an_overflow() {
        // No permit at all, so the load shedder refuses every operation.
        let frames = live_and_one_shot_subscribe_frames(ServerConfig {
            max_concurrent_operations: 0,
            ..ServerConfig::default()
        })
        .await;

        assert!(
            frames.len() == 3
                && starts_with_live_empty_snapshot_then_overflow(&frames)
                && is_query_failed(&frames[2], "once"),
            "an empty snapshot and the overflow for the live subscribe, then QUERY_FAILED for \
             the one-shot one: {frames:?}"
        );
    }

    // -----------------------------------------------------------------------
    // QUERY_SUB off the global worker, and an answer for every one (TG-LIVE-006)
    // -----------------------------------------------------------------------

    use std::time::Duration;
    use tower::ServiceExt;

    /// Answers every operation at once with a `PONG`: the sync and coordination
    /// services of these tests, which only need to answer.
    #[derive(Clone)]
    struct AnswersAtOnce;

    impl tower::Service<Operation> for AnswersAtOnce {
        type Response = OperationResponse;
        type Error = OperationError;
        type Future = std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<OperationResponse, OperationError>> + Send>,
        >;

        fn poll_ready(
            &mut self,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn call(&mut self, _op: Operation) -> Self::Future {
            Box::pin(async {
                Ok(OperationResponse::Message(Box::new(TopGunMessage::Pong(
                    topgun_core::messages::PongData {
                        timestamp: 0,
                        server_time: 0,
                    },
                ))))
            })
        }
    }

    /// A real query service behind the real pipeline on one dispatcher, a CRDT
    /// service over the same registries, a subscriber connection `conn` whose
    /// channel `dispatch_one_message` answers on, and a writer connection.
    struct SubscribeFixture {
        svc: Arc<QueryService>,
        crdt: Arc<CrdtService>,
        query_registry: Arc<QueryRegistry>,
        dispatcher: Arc<PartitionDispatcher>,
        classify_svc: OperationService,
        conn: Arc<ConnectionHandle>,
        /// `conn`'s subscribe slots, as its read loop would hold them.
        slots: Arc<Semaphore>,
        rx: mpsc::Receiver<OutboundMessage>,
        writer: ConnectionId,
        _writer_rx: mpsc::Receiver<OutboundMessage>,
    }

    /// Two scan permits: one held scan leaves one.
    fn two_scans(svc: QueryService) -> QueryService {
        svc.with_scan_permits(2)
    }

    /// `tune` sets the query service's bounds.
    fn subscribe_fixture(
        server_config: ServerConfig,
        tune: impl FnOnce(QueryService) -> QueryService,
        evaluator: Option<&Arc<PolicyEvaluator>>,
    ) -> SubscribeFixture {
        let server_config = Arc::new(server_config);
        let factory = Arc::new(RecordStoreFactory::new(
            StorageConfig::default(),
            Arc::new(NullDataStore),
            Vec::new(),
        ));
        let connections = Arc::new(ConnectionRegistry::new());
        let query_registry = Arc::new(QueryRegistry::new());
        let svc = Arc::new(tune(QueryService::new(
            Arc::clone(&query_registry),
            Arc::clone(&factory),
            Arc::clone(&connections),
            10_000,
            None,
            #[cfg(feature = "datafusion")]
            None,
        )));
        let hlc = Arc::new(parking_lot::Mutex::new(HLC::new(
            "subscribe-test-node".to_string(),
            Box::new(SystemClock),
        )));
        let crdt = Arc::new(CrdtService::new(
            factory,
            Arc::clone(&connections),
            Arc::new(WriteAdmission::new(
                Arc::new(SecurityConfig::default()),
                Arc::clone(&hlc),
            )),
            Arc::clone(&query_registry),
            Arc::new(SchemaService::new()),
        ));
        let dispatch_config = DispatchConfig {
            worker_count: 1,
            channel_buffer_size: 64,
        };
        let dispatcher = Arc::new(PartitionDispatcher::new(&dispatch_config, || {
            let mut router = OperationRouter::new();
            router.register(service_names::QUERY, Arc::clone(&svc));
            router.register(service_names::SYNC, AnswersAtOnce);
            router.register(service_names::COORDINATION, AnswersAtOnce);
            build_operation_pipeline(router, &server_config, evaluator.cloned())
        }));
        let (conn, rx) = connections.register(ConnectionKind::Client, &ConnectionConfig::default());
        let (writer, writer_rx) =
            connections.register(ConnectionKind::Client, &ConnectionConfig::default());
        SubscribeFixture {
            svc,
            crdt,
            query_registry,
            dispatcher,
            classify_svc: OperationService::new(hlc, server_config),
            conn,
            slots: Arc::new(Semaphore::new(SUBSCRIBE_SLOTS_PER_CONNECTION)),
            rx,
            writer: writer.id,
            _writer_rx: writer_rx,
        }
    }

    /// A `QUERY_SUB` of `map`, one-shot or live, with `cursor`.
    fn query_sub(
        query_id: &str,
        map: &str,
        snapshot_only: bool,
        cursor: Option<&str>,
    ) -> TopGunMessage {
        TopGunMessage::QuerySub(topgun_core::messages::QuerySubMessage {
            payload: topgun_core::messages::QuerySubPayload {
                query_id: query_id.to_string(),
                map_name: map.to_string(),
                query: Query {
                    cursor: cursor.map(str::to_string),
                    ..Query::default()
                },
                snapshot_only,
                ..Default::default()
            },
        })
    }

    fn ping() -> TopGunMessage {
        TopGunMessage::Ping(topgun_core::messages::PingData { timestamp: 1 })
    }

    fn sync_init(map: &str) -> TopGunMessage {
        TopGunMessage::SyncInit(topgun_core::messages::SyncInitMessage {
            map_name: map.to_string(),
            last_sync_timestamp: None,
        })
    }

    impl SubscribeFixture {
        /// Hands `msg` to `dispatch_one_message` as the subscriber, a
        /// `QUERY_SUB` taking one of its slots.
        async fn send(&self, msg: TopGunMessage) {
            dispatch_one_message(
                msg,
                &FrameConnection::of(&self.conn),
                Some(fold_principal()),
                &self.classify_svc,
                &self.dispatcher,
                Some(&mut FrameSubscribes {
                    slots: self.slots.clone(),
                    remaining: 1,
                    done: None,
                }),
            )
            .await;
        }

        /// The next frame on the subscriber's channel, within `within`.
        async fn next_frame(&mut self, within: Duration) -> Option<TopGunMessage> {
            let frame = tokio::time::timeout(within, self.rx.recv()).await.ok()??;
            let bytes = frame.payload().expect("a frame").to_vec();
            Some(decode_frames(&[bytes]).remove(0))
        }

        /// The frames already on the subscriber's channel.
        fn queued(&mut self) -> Vec<TopGunMessage> {
            let mut frames = Vec::new();
            while let Ok(frame) = self.rx.try_recv() {
                frames.push(frame.payload().expect("a frame").to_vec());
            }
            decode_frames(&frames)
        }

        /// Puts `key` = `{"v": value}` on `map` as the writer, and waits until
        /// its fan-out is delivered (or captured).
        async fn write(&self, map: &str, key: &str, value: i64) {
            let stamp = Timestamp {
                millis: 1_700_000_000_000,
                counter: 0,
                node_id: "subscribe-test".to_string(),
            };
            let mut ctx = crate::service::operation::OperationContext::new(
                1,
                service_names::CRDT,
                stamp.clone(),
                5000,
            );
            ctx.connection_id = Some(self.writer);
            ctx.partition_id = Some(hash_to_partition(key));
            let op = ClientOp {
                map_name: map.to_string(),
                key: key.to_string(),
                record: Some(Some(LWWRecord {
                    value: Some(rmpv::Value::Map(vec![(
                        rmpv::Value::from("v"),
                        rmpv::Value::from(value),
                    )])),
                    timestamp: stamp,
                    ttl_ms: None,
                })),
                ..ClientOp::default()
            };
            Arc::clone(&self.crdt)
                .oneshot(Operation::ClientOp {
                    ctx,
                    payload: topgun_core::messages::ClientOpMessage { payload: op },
                })
                .await
                .expect("the write applies");
            self.query_registry.fence_lanes().await;
        }
    }

    /// TG-LIVE-006: a live subscribe held in its scan does not hold the global
    /// worker: a `PING`, a `SYNC_INIT` and a one-shot query on another map, on
    /// the same dispatcher, are answered while it is held.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_held_subscribe_does_not_hold_the_global_worker() {
        let mut fx = subscribe_fixture(ServerConfig::default(), two_scans, None);
        let mut hold = fx.svc.test_hold_after_scan("held");
        let live = {
            let classify_svc = OperationService::new(
                Arc::new(parking_lot::Mutex::new(HLC::new(
                    "held".to_string(),
                    Box::new(SystemClock),
                ))),
                Arc::new(ServerConfig::default()),
            );
            let dispatcher = Arc::clone(&fx.dispatcher);
            let conn = FrameConnection::of(&fx.conn);
            tokio::spawn(async move {
                dispatch_one_message(
                    query_sub("held", "m", false, None),
                    &conn,
                    Some(fold_principal()),
                    &classify_svc,
                    &dispatcher,
                    None,
                )
                .await;
            })
        };
        hold.wait_reached().await;

        let answered = tokio::time::timeout(Duration::from_secs(1), async {
            fx.send(ping()).await;
            fx.send(sync_init("m")).await;
            fx.send(query_sub("once", "other", true, None)).await;
            let mut frames = Vec::new();
            while frames.len() < 3 {
                frames.extend(fx.next_frame(Duration::from_secs(1)).await);
            }
            frames
        })
        .await
        .expect("a PING, a SYNC_INIT and a one-shot are answered while the subscribe is held");
        let pongs = answered
            .iter()
            .filter(|f| matches!(f, TopGunMessage::Pong(_)))
            .count();
        assert_eq!(pongs, 2, "the PING and the SYNC_INIT: {answered:?}");
        assert!(
            answered
                .iter()
                .any(|f| matches!(f, TopGunMessage::QueryResp(r)
                if r.payload.query_id == "once" && r.payload.code.is_none())),
            "the one-shot's answer: {answered:?}"
        );
        assert!(
            !answered
                .iter()
                .any(|f| matches!(f, TopGunMessage::QueryResp(r)
                if r.payload.query_id == "held")),
            "nothing of the held subscribe yet: {answered:?}"
        );
        hold.release();
        live.await.expect("the live subscribe's dispatch ends");
    }

    /// TG-LIVE-006: a live subscribe whose scan outlasts the operation timeout
    /// delivers its snapshot, with the write made meanwhile folded in, not the
    /// overflow answer.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_subscribe_slower_than_the_operation_timeout_delivers_its_snapshot() {
        let mut fx = subscribe_fixture(
            ServerConfig {
                default_operation_timeout_ms: 50,
                ..ServerConfig::default()
            },
            two_scans,
            None,
        );
        let mut hold = fx.svc.test_hold_after_scan("slow");
        fx.send(query_sub("slow", "m", false, None)).await;
        hold.wait_reached().await;
        fx.write("m", "k", 7).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        hold.release();

        // The write's SERVER_EVENT reaches the subscriber of the map too.
        let snapshot = loop {
            let frame = fx
                .next_frame(Duration::from_secs(2))
                .await
                .expect("the snapshot");
            match frame {
                TopGunMessage::QueryResp(resp) => break resp,
                TopGunMessage::ServerEvent { .. } => {}
                other => panic!("a QUERY_RESP or a SERVER_EVENT: {other:?}"),
            }
        };
        assert_eq!(snapshot.payload.query_id, "slow");
        assert_eq!(snapshot.payload.code, None, "a snapshot, not an overflow");
        assert!(
            snapshot.payload.results.iter().any(|e| e.key == "k"),
            "the write made during the scan is folded in: {snapshot:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
        let rest = fx.queued();
        assert!(
            !rest.iter().any(|f| matches!(f, TopGunMessage::QueryResp(r)
                if r.payload.code.as_deref() == Some(QUERY_SNAPSHOT_OVERFLOW))),
            "no overflow follows: {rest:?}"
        );
    }

    /// TG-LIVE-006: a one-shot and a live `QUERY_SUB` that fail (an undecodable
    /// cursor) each get one `QUERY_RESP` with their id and `QUERY_FAILED`, whose
    /// text names the error's kind and nothing of its message; each is counted.
    #[test]
    fn a_failed_one_shot_and_live_subscribe_are_answered_query_failed() {
        let recorder = PrometheusBuilder::new().build_recorder();
        let render = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime")
                .block_on(async {
                    let mut fx = subscribe_fixture(ServerConfig::default(), two_scans, None);
                    fx.send(query_sub("once", "m", true, Some("not-a-cursor")))
                        .await;
                    fx.send(query_sub("live", "m", false, Some("not-a-cursor")))
                        .await;
                    let frames = fx.queued();
                    assert!(
                        frames.len() == 2
                            && is_query_failed(&frames[0], "once")
                            && is_query_failed(&frames[1], "live"),
                        "one QUERY_FAILED each: {frames:?}"
                    );
                    for frame in &frames {
                        let TopGunMessage::QueryResp(resp) = frame else {
                            unreachable!()
                        };
                        let error = resp.payload.error.as_deref().unwrap_or_default();
                        assert!(!error.contains("cursor"), "{error}");
                        assert_eq!(error, "the query could not be served: internal");
                    }
                });
        });
        let rendered = render.render();
        assert!(
            rendered
                .lines()
                .any(|line| line == "topgun_query_sub_failures_total{kind=\"internal\"} 2"),
            "{rendered}"
        );
    }

    /// TG-LIVE-006: the transport counts each error answer to a `QUERY_SUB` by
    /// kind — the empty snapshot and overflow of a live one and the
    /// `QUERY_FAILED` of a one-shot one, ended by the operation timeout or shed.
    #[test]
    fn transport_answers_to_a_query_sub_are_counted_by_kind() {
        let recorder = PrometheusBuilder::new().build_recorder();
        let render = recorder.handle();
        let count = |kind: &str| {
            let series = format!("topgun_query_sub_failures_total{{kind=\"{kind}\"}} ");
            render
                .render()
                .lines()
                .find_map(|line| line.strip_prefix(series.as_str()).map(str::to_string))
        };
        metrics::with_local_recorder(&recorder, || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");
            runtime.block_on(live_and_one_shot_subscribe_frames(ServerConfig {
                default_operation_timeout_ms: 50,
                ..ServerConfig::default()
            }));
            assert_eq!(
                count("timeout").as_deref(),
                Some("2"),
                "the two timed-out answers"
            );
            runtime.block_on(live_and_one_shot_subscribe_frames(ServerConfig {
                max_concurrent_operations: 0,
                ..ServerConfig::default()
            }));
            assert_eq!(
                count("overloaded").as_deref(),
                Some("2"),
                "the two shed answers"
            );
        });
    }

    /// TG-LIVE-006: past the bound of admitted subscribe tasks, a live
    /// `QUERY_SUB` is answered with the empty snapshot and the overflow and a
    /// one-shot one with `QUERY_FAILED`, nothing of either is reserved, and once
    /// the held task ends the next subscribe is served.
    #[tokio::test(flavor = "multi_thread")]
    async fn subscribes_past_the_task_bound_are_answered_at_the_transport() {
        let mut fx = subscribe_fixture(
            ServerConfig::default(),
            |svc| svc.with_scan_permits(2).with_subscribe_tasks_max(1),
            None,
        );
        let mut hold = fx.svc.test_hold_after_scan("held");
        let held_end = fx.svc.test_tail_end(fx.conn.id, "held");
        fx.send(query_sub("held", "m", false, None)).await;
        hold.wait_reached().await;

        fx.send(query_sub("live", "m", false, None)).await;
        fx.send(query_sub("once", "m", true, None)).await;
        let frames = fx.queued();
        assert!(
            frames.len() == 3
                && starts_with_live_empty_snapshot_then_overflow(&frames)
                && is_query_failed(&frames[2], "once"),
            "[empty, overflow] for the live one, QUERY_FAILED for the one-shot: {frames:?}"
        );
        assert_eq!(
            frames_error(&frames[2]),
            "the query could not be served: overloaded"
        );
        let conn = fx.conn.id;
        assert!(!fx.query_registry.is_reserved("m", conn, "live"));
        assert!(fx
            .query_registry
            .get_subscription("m", conn, "live")
            .is_none());
        // `held` keeps its slot and a refused subscribe gives its own back, so
        // more refusals than the connection has slots are each answered.
        for _ in 0..40 {
            tokio::time::timeout(
                Duration::from_secs(2),
                fx.send(query_sub("live", "m", false, None)),
            )
            .await
            .expect("a refused subscribe is dispatched within 2 s");
            let frames = fx.queued();
            assert!(
                frames.len() == 2 && starts_with_live_empty_snapshot_then_overflow(&frames),
                "[empty, overflow]: {frames:?}"
            );
        }

        hold.release();
        // Its admission is given back before its end is signalled.
        assert!(matches!(held_end.ended().await, TailEnd::Completed(Ok(_))));
        let first = fx.next_frame(Duration::from_secs(2)).await;
        assert!(
            matches!(&first, Some(TopGunMessage::QueryResp(r)) if r.payload.query_id == "held"),
            "{first:?}"
        );
        let end = fx.svc.test_tail_end(conn, "next");
        fx.send(query_sub("next", "m", false, None)).await;
        assert!(matches!(end.ended().await, TailEnd::Completed(Ok(_))));
        let next = fx.next_frame(Duration::from_secs(2)).await;
        assert!(
            matches!(&next, Some(TopGunMessage::QueryResp(r))
                if r.payload.query_id == "next" && r.payload.code.is_none()),
            "{next:?}"
        );
    }

    /// TG-LIVE-006: a `QUERY_SUB` the policy refuses runs no part of the
    /// subscribe — nothing is reserved or registered, no task is spawned — and is
    /// answered with one `QUERY_FAILED` only. The live and the one-shot case run
    /// one after the other: a service has one hold of each kind.
    #[test]
    fn a_policy_refused_subscribe_registers_nothing_and_is_answered() {
        let recorder = PrometheusBuilder::new().build_recorder();
        let render = recorder.handle();
        let tasks = || {
            render
                .render()
                .lines()
                .find_map(|line| line.strip_prefix("topgun_query_subscribe_tasks "))
                .map(str::to_string)
        };
        metrics::with_local_recorder(&recorder, || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime")
                .block_on(async {
                    let policy_store = Arc::new(InMemoryPolicyStore::new());
                    policy_store
                        .upsert_policy(PermissionPolicy {
                            id: "deny-secret".to_string(),
                            map_pattern: "secret".to_string(),
                            key_pattern: None,
                            action: PermissionAction::Read,
                            effect: PolicyEffect::Deny,
                            condition: None,
                        })
                        .await
                        .expect("policy upsert");
                    let evaluator = Arc::new(PolicyEvaluator::new(
                        Arc::clone(&policy_store) as Arc<dyn PolicyStore>
                    ));
                    let mut fx =
                        subscribe_fixture(ServerConfig::default(), two_scans, Some(&evaluator));
                    let conn = fx.conn.id;

                    // Live.
                    let mut register_hold = fx.svc.test_hold_after_register("live");
                    let mut scan_hold = fx.svc.test_hold_after_scan("live");
                    let mut live_end = fx.svc.test_tail_end(conn, "live");
                    fx.send(query_sub("live", "secret", false, None)).await;
                    let frames = fx.queued();
                    assert!(
                        frames.len() == 1 && is_query_failed(&frames[0], "live"),
                        "one QUERY_FAILED: {frames:?}"
                    );
                    assert_eq!(
                        frames_error(&frames[0]),
                        "the query could not be served: forbidden"
                    );
                    assert!(!fx.query_registry.is_reserved("secret", conn, "live"));
                    assert!(fx
                        .query_registry
                        .get_subscription("secret", conn, "live")
                        .is_none());
                    assert_eq!(tasks().as_deref(), Some("0"));
                    assert!(fx.next_frame(Duration::from_millis(300)).await.is_none());
                    assert!(!live_end.is_ended(), "no task was spawned");
                    assert!(
                        !register_hold.is_reached(),
                        "the registration hold was reached"
                    );
                    assert!(!scan_hold.is_reached(), "the scan hold was reached");

                    // One-shot: its scan passes no hold.
                    let mut once_end = fx.svc.test_tail_end(conn, "once");
                    fx.send(query_sub("once", "secret", true, None)).await;
                    let frames = fx.queued();
                    assert!(
                        frames.len() == 1 && is_query_failed(&frames[0], "once"),
                        "one QUERY_FAILED: {frames:?}"
                    );
                    assert_eq!(tasks().as_deref(), Some("0"));
                    assert!(fx.next_frame(Duration::from_millis(300)).await.is_none());
                    assert!(!once_end.is_ended(), "no task was spawned");
                    assert_eq!(fx.query_registry.subscription_count(), 0);
                });
        });
    }

    /// The `error` text of a `QUERY_RESP`.
    fn frames_error(frame: &TopGunMessage) -> &str {
        match frame {
            TopGunMessage::QueryResp(resp) => resp.payload.error.as_deref().unwrap_or_default(),
            other => panic!("a QUERY_RESP: {other:?}"),
        }
    }

    /// A WebSocket client of a [`SocketServer`].
    type SocketClient = WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

    /// A query service behind the real pipeline and the real `/ws` handler on
    /// a loopback socket, with one client connected as `conn`, whose metrics
    /// `render` reads.
    struct SocketServer {
        svc: Arc<QueryService>,
        registry: Arc<ConnectionRegistry>,
        query_registry: Arc<QueryRegistry>,
        conn: ConnectionId,
        client: SocketClient,
        render: metrics_exporter_prometheus::PrometheusHandle,
        dispatcher: Arc<PartitionDispatcher>,
        /// The undrained global inbox of a server built with its global worker
        /// parked; dropping it closes that inbox.
        parked_global: Option<mpsc::Receiver<DispatchRequest>>,
    }

    /// Runs `test` against a [`SocketServer`] whose query service `tune` sets,
    /// on a current-thread runtime under a local recorder. `PING` is answered
    /// at once. The global worker's inbox (64) is above a connection's 32
    /// dispatches in flight, so it never sheds here.
    fn on_socket_server<T, F: std::future::Future<Output = T>>(
        tune: impl FnOnce(QueryService) -> QueryService,
        test: impl FnOnce(SocketServer) -> F,
    ) -> T {
        let budgets = AppState::op_budgets_for(&NetworkConfig::default());
        on_socket_server_with(tune, false, budgets, test)
    }

    /// [`on_socket_server`], with these budgets, and with the global worker
    /// parked when `park_global`: nothing drains the global inbox, whose
    /// receiver the test gets in `parked_global`.
    fn on_socket_server_with<T, F: std::future::Future<Output = T>>(
        tune: impl FnOnce(QueryService) -> QueryService,
        park_global: bool,
        op_budgets: Arc<SubjectBudgets>,
        test: impl FnOnce(SocketServer) -> F,
    ) -> T {
        let recorder = PrometheusBuilder::new().build_recorder();
        let render = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime")
                .block_on(async move {
                    let server_config = Arc::new(ServerConfig::default());
                    let factory = Arc::new(RecordStoreFactory::new(
                        StorageConfig::default(),
                        Arc::new(NullDataStore),
                        Vec::new(),
                    ));
                    let registry = Arc::new(ConnectionRegistry::new());
                    let query_registry = Arc::new(QueryRegistry::new());
                    let svc = Arc::new(tune(QueryService::new(
                        Arc::clone(&query_registry),
                        factory,
                        Arc::clone(&registry),
                        10_000,
                        None,
                        #[cfg(feature = "datafusion")]
                        None,
                    )));
                    let dispatch_config = DispatchConfig {
                        worker_count: 1,
                        channel_buffer_size: 64,
                    };
                    let pipeline = || {
                        let mut router = OperationRouter::new();
                        router.register(service_names::QUERY, Arc::clone(&svc));
                        router.register(service_names::COORDINATION, AnswersAtOnce);
                        build_operation_pipeline(router, &server_config, None)
                    };
                    let (dispatcher, parked_global) = if park_global {
                        let (dispatcher, global) =
                            PartitionDispatcher::with_parked_global(&dispatch_config, pipeline);
                        (dispatcher, Some(global))
                    } else {
                        (PartitionDispatcher::new(&dispatch_config, pipeline), None)
                    };
                    let dispatcher = Arc::new(dispatcher);
                    let hlc = Arc::new(parking_lot::Mutex::new(HLC::new(
                        "socket-test-node".to_string(),
                        Box::new(SystemClock),
                    )));
                    let state = AppState {
                        registry: Arc::clone(&registry),
                        query_registry: Some(Arc::clone(&query_registry)),
                        operation_service: Some(Arc::new(OperationService::new(
                            hlc,
                            Arc::clone(&server_config),
                        ))),
                        dispatcher: Some(Arc::clone(&dispatcher)),
                        op_budgets,
                        ..AppState::for_test()
                    };
                    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                        .await
                        .expect("bind");
                    let addr = listener.local_addr().expect("local addr");
                    let app = axum::Router::new()
                        .route("/ws", axum::routing::get(ws_upgrade_handler))
                        .with_state(state);
                    tokio::spawn(async move {
                        let _ = axum::serve(listener, app).await;
                    });
                    let (client, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws"))
                        .await
                        .expect("connect");
                    let conn = tokio::time::timeout(Duration::from_secs(1), async {
                        loop {
                            if let Some(handle) = registry.connections().into_iter().next() {
                                return handle.id;
                            }
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                    })
                    .await
                    .expect("the connection registers");
                    test(SocketServer {
                        svc,
                        registry,
                        query_registry,
                        conn,
                        client,
                        render,
                        dispatcher,
                        parked_global,
                    })
                    .await
                })
        })
    }

    /// Splits `client`: from now on a task of its own decodes and collects
    /// every frame the server sends, so the server's outbound channel never
    /// fills while a test is still sending.
    fn read_frames(
        client: SocketClient,
    ) -> (
        futures_util::stream::SplitSink<SocketClient, Message>,
        mpsc::UnboundedReceiver<TopGunMessage>,
    ) {
        let (sink, mut stream) = client.split();
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(Ok(frame)) = stream.next().await {
                if let Message::Binary(bytes) = frame {
                    if let Ok(msg) = rmp_serde::from_slice(&bytes) {
                        let _ = tx.send(msg);
                    }
                }
            }
        });
        (sink, rx)
    }

    /// Sends `msg` as one binary frame, within 2 s.
    async fn send_frame<S>(sink: &mut S, msg: &TopGunMessage)
    where
        S: Sink<Message> + Unpin,
        S::Error: std::fmt::Debug,
    {
        let frame = rmp_serde::to_vec_named(msg).expect("encodes");
        tokio::time::timeout(
            Duration::from_secs(2),
            sink.send(Message::Binary(frame.into())),
        )
        .await
        .expect("the frame is sent within 2 s")
        .expect("send");
    }

    /// Moves frames from `rx` into `seen` until `done(seen)` holds or `within`
    /// passes; whether it held.
    async fn collect_until(
        rx: &mut mpsc::UnboundedReceiver<TopGunMessage>,
        seen: &mut Vec<TopGunMessage>,
        within: Duration,
        done: impl Fn(&[TopGunMessage]) -> bool,
    ) -> bool {
        let deadline = tokio::time::Instant::now() + within;
        while !done(seen) {
            match tokio::time::timeout_at(deadline, rx.recv()).await {
                Ok(Some(frame)) => seen.push(frame),
                _ => return false,
            }
        }
        true
    }

    /// Checks `holds` every 10 ms until it holds or `within` passes; whether
    /// it held.
    async fn eventually(within: Duration, mut holds: impl FnMut() -> bool) -> bool {
        tokio::time::timeout(within, async {
            while !holds() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .is_ok()
    }

    const SLOT_WAITERS: &str = "topgun_query_subscribe_slot_waiters";
    const SLOT_OLDEST_WAIT: &str = "topgun_query_subscribe_slot_oldest_wait_seconds";
    const SUBSCRIBE_TASKS: &str = "topgun_query_subscribe_tasks";
    const OVERLOADED: &str = "topgun_query_sub_failures_total{kind=\"overloaded\"}";

    /// The value `series` renders, if it renders.
    fn rendered(
        render: &metrics_exporter_prometheus::PrometheusHandle,
        series: &str,
    ) -> Option<f64> {
        render
            .render()
            .lines()
            .find_map(|line| line.strip_prefix(series)?.strip_prefix(' ')?.parse().ok())
    }

    /// The subscribe series `render` renders, for a failure message.
    fn subscribe_series(render: &metrics_exporter_prometheus::PrometheusHandle) -> String {
        render
            .render()
            .lines()
            .filter(|line| line.starts_with("topgun_query_sub"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The `QUERY_RESP`s among `frames` of a query id starting with `prefix`,
    /// answered with `code`.
    fn answers(frames: &[TopGunMessage], prefix: &str, code: Option<&str>) -> usize {
        frames
            .iter()
            .filter(|frame| {
                matches!(frame, TopGunMessage::QueryResp(resp)
                if resp.payload.query_id.starts_with(prefix)
                    && resp.payload.code.as_deref() == code)
            })
            .count()
    }

    /// The subscribe-slot waiters are counted process-wide, so a `QUERY_SUB`
    /// waiting for a slot in one test would be counted in another's render.
    /// The tests that can make one wait, or that read the slot gauges, take
    /// this lock for their whole run.
    static SLOT_GAUGE_TESTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn slot_gauge_lock() -> std::sync::MutexGuard<'static, ()> {
        SLOT_GAUGE_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    // -----------------------------------------------------------------------
    // A QUERY_SUB the server cannot read (TG-LIVE-006)
    // -----------------------------------------------------------------------

    const UNREADABLE: &str = "topgun_query_sub_failures_total{kind=\"unreadable_query\"}";
    const NOT_READ: &str = "the query could not be read by this server";
    const NOT_COMPILED: &str =
        "a regular expression of the query is invalid, or its patterns are too many or too large";
    const TOKENS: u32 = 100;

    fn object(fields: &[(&str, rmpv::Value)]) -> rmpv::Value {
        rmpv::Value::Map(
            fields
                .iter()
                .map(|(name, value)| (rmpv::Value::from(*name), value.clone()))
                .collect(),
        )
    }

    /// The bytes of a message of type `kind` whose query has `predicate`.
    fn raw_query(
        kind: &str,
        query_id: &str,
        snapshot_only: bool,
        predicate: rmpv::Value,
    ) -> Vec<u8> {
        let payload = object(&[
            ("queryId", query_id.into()),
            ("mapName", "m".into()),
            ("query", object(&[("predicate", predicate)])),
            ("snapshotOnly", snapshot_only.into()),
        ]);
        let mut bytes = Vec::new();
        rmpv::encode::write_value(
            &mut bytes,
            &object(&[("type", kind.into()), ("payload", payload)]),
        )
        .expect("encodes");
        bytes
    }

    fn predicate(op: &str, value: &str) -> rmpv::Value {
        object(&[
            ("op", op.into()),
            ("attribute", "a".into()),
            ("value", value.into()),
        ])
    }

    /// A `BATCH` of messages already encoded.
    fn batch_of(items: &[Vec<u8>]) -> Vec<u8> {
        let mut data = Vec::new();
        for item in items {
            data.extend_from_slice(&u32::try_from(item.len()).expect("fits").to_be_bytes());
            data.extend_from_slice(item);
        }
        let count = u32::try_from(items.len()).expect("fits");
        rmp_serde::to_vec_named(&TopGunMessage::Batch(BatchMessage { count, data }))
            .expect("encodes")
    }

    async fn send_bytes<S>(sink: &mut S, frame: Vec<u8>)
    where
        S: Sink<Message> + Unpin,
        S::Error: std::fmt::Debug,
    {
        sink.send(Message::Binary(frame.into()))
            .await
            .expect("send");
    }

    /// Nothing arrives for 200 ms.
    async fn stays_quiet(rx: &mut mpsc::UnboundedReceiver<TopGunMessage>) {
        let more = tokio::time::timeout(Duration::from_millis(200), rx.recv()).await;
        assert!(more.is_err(), "no further frame: {more:?}");
    }

    /// TG-LIVE-006, TG-DISP-001, TG-RATE-001: a `QUERY_SUB` with an operator
    /// the server does not know, and one whose pattern does not compile, live
    /// and one-shot, each get one `QUERY_FAILED` that holds nothing of the
    /// request, top-level and inside a `BATCH`, where the query beside them is
    /// served. Nothing is registered, each costs one operation, and all are
    /// counted under one kind, which renders before the first.
    #[test]
    fn a_query_sub_the_server_cannot_read_is_answered_once_and_charged_once() {
        // Refilled by one a second, so what the frames cost can be read back.
        let budgets = Arc::new(SubjectBudgets::new(1, TOKENS));
        on_socket_server_with(
            |svc| svc,
            false,
            Arc::clone(&budgets),
            |server| async move {
                let SocketServer {
                    query_registry,
                    client,
                    render,
                    ..
                } = server;
                assert_eq!(rendered(&render, UNREADABLE), Some(0.0));
                let (mut sink, mut rx) = read_frames(client);
                let mut expected = std::collections::BTreeMap::new();
                let mut unreadable = |place: &str| -> Vec<Vec<u8>> {
                    let mut frames = Vec::new();
                    for (op, value, error) in [
                        ("contains", "secret", NOT_READ),
                        ("regex", "secret(?=x)", NOT_COMPILED),
                    ] {
                        for snapshot_only in [true, false] {
                            let id = format!("{place}-{op}-{snapshot_only}");
                            let predicate = predicate(op, value);
                            frames.push(raw_query("QUERY_SUB", &id, snapshot_only, predicate));
                            expected.insert(id, Some(error));
                        }
                    }
                    frames
                };
                let mut frames: Vec<_> = (0..5)
                    .flat_map(|n| unreadable(&format!("top{n}")))
                    .collect();
                let mut inner = unreadable("inner");
                inner.push(raw_query(
                    "QUERY_SUB",
                    "good",
                    true,
                    predicate("regex", r"\d"),
                ));
                frames.push(batch_of(&inner));
                expected.insert("good".to_string(), None);
                for frame in frames {
                    send_bytes(&mut sink, frame).await;
                }

                let mut seen = Vec::new();
                collect_until(&mut rx, &mut seen, Duration::from_secs(5), |seen| {
                    seen.len() == expected.len()
                })
                .await;
                let mut answered = std::collections::BTreeMap::new();
                for frame in &seen {
                    let TopGunMessage::QueryResp(resp) = frame else {
                        panic!("a QUERY_RESP: {frame:?}");
                    };
                    let failed = resp.payload.code.as_deref() == Some(QUERY_FAILED);
                    let error = resp.payload.error.as_deref();
                    assert_eq!(failed, error.is_some(), "{resp:?}");
                    let id = resp.payload.query_id.clone();
                    assert!(answered.insert(id, error).is_none(), "twice: {resp:?}");
                }
                assert_eq!(answered, expected);
                stays_quiet(&mut rx).await;

                assert_eq!(query_registry.subscription_count(), 0);
                assert_eq!(rendered(&render, UNREADABLE), Some(24.0));
                // 25 operations. Free, the 20 top-level ones would leave 95;
                // charged twice, the four inner ones would leave 71.
                let budget = budgets.handle(&CallerKeys::for_caller(None, None));
                assert!(matches!(budget.charge(TOKENS - 15), Charge::Refused { .. }));
                assert!(matches!(budget.charge(TOKENS - 25), Charge::Allowed));
            },
        );
    }

    /// The bytes of a search message of type `kind` with `extra` fields.
    fn raw_search(kind: &str, id: &str, extra: &[(&str, rmpv::Value)]) -> Vec<u8> {
        let id_field = if kind.ends_with("_SUB") {
            "subscriptionId"
        } else {
            "requestId"
        };
        let mut fields = vec![
            (id_field, id.into()),
            ("mapName", "secret".into()),
            ("query", "q".into()),
            ("queryText", "q".into()),
            ("methods", vec![rmpv::Value::from("fullText")].into()),
            ("k", 10.into()),
        ];
        fields.extend(extra.iter().cloned());
        let mut bytes = Vec::new();
        rmpv::encode::write_value(
            &mut bytes,
            &object(&[("type", kind.into()), ("payload", object(&fields))]),
        )
        .expect("encodes");
        bytes
    }

    /// TG-SRCH-001: a search of each of the four types that is well formed but
    /// holds something the server cannot decode is answered once, under its
    /// id, with a fixed text; top-level and inside a `BATCH`, one operation
    /// each. One that is malformed, too deep or without its id gets nothing.
    #[test]
    fn a_search_the_server_cannot_read_is_answered_once_and_charged_once() {
        let kinds = ["SEARCH", "SEARCH_SUB", "HYBRID_SEARCH", "HYBRID_SEARCH_SUB"];
        let limit = ("options", object(&[("limit", 1.5.into())]));
        let unknown = ("predicate", predicate("no-such-operator", "secret"));
        let unreadable = |id: &str| -> Vec<Vec<u8>> {
            kinds
                .iter()
                .enumerate()
                .map(|(n, kind)| {
                    let extra = [if n < 2 { &limit } else { &unknown }.clone()];
                    raw_search(kind, &format!("{id}-{n}"), &extra)
                })
                .collect()
        };
        let (top, inner) = (unreadable("top"), batch_of(&unreadable("inner")));
        let mut cut = raw_search("SEARCH", "cut", std::slice::from_ref(&limit));
        cut.truncate(cut.len() - 3);
        let budgets = Arc::new(SubjectBudgets::new(1, TOKENS));
        on_socket_server_with(
            |svc| svc,
            false,
            Arc::clone(&budgets),
            |server| async move {
                let (mut sink, mut rx) = read_frames(server.client);
                for frame in top {
                    send_bytes(&mut sink, frame).await;
                }
                send_bytes(&mut sink, inner).await;
                let mut seen = Vec::new();
                collect_until(&mut rx, &mut seen, Duration::from_secs(5), |seen| {
                    seen.len() == 8
                })
                .await;
                let mut answers: Vec<_> = seen.iter().map(search_failure).collect();
                answers.sort();
                let text = "the search could not be read by this server";
                let mut expected = search_failures("inner", text);
                expected.extend(search_failures("top", text));
                expected.sort();
                assert_eq!(answers, expected);

                let mut deep = predicate("eq", "x");
                for _ in 0..300 {
                    deep = object(&[
                        ("op", "not".into()),
                        ("children", rmpv::Value::Array(vec![deep])),
                    ]);
                }
                for frame in [
                    raw_search("HYBRID_SEARCH", "deep", &[("predicate", deep)]),
                    cut,
                    // `requestId` is not the id of a subscription.
                    raw_search("SEARCH_UNSUB", "other", &[]),
                ] {
                    send_bytes(&mut sink, frame).await;
                }
                stays_quiet(&mut rx).await;

                // Eight operations, one per answer.
                let budget = budgets.handle(&CallerKeys::for_caller(None, None));
                assert!(matches!(budget.charge(TOKENS - 4), Charge::Refused { .. }));
                assert!(matches!(budget.charge(TOKENS - 8), Charge::Allowed));
            },
        );
    }

    /// TG-LIVE-006 (c): the read loop waits until each `SEARCH_SUB`,
    /// `SEARCH_UNSUB`, `HYBRID_SEARCH_SUB` and `HYBRID_SEARCH_UNSUB` is in the
    /// global worker's inbox, top-level and inside a `BATCH`, and none of them
    /// takes a subscribe slot. A one-shot search is not waited for.
    #[tokio::test]
    async fn live_search_frames_are_counted_and_take_no_subscribe_slot() {
        use topgun_core::messages::{HybridSearchUnsubPayload, SearchUnsubPayload};

        let [once, live, hybrid_once, hybrid_live] = searches("s");
        let ordered = [
            live,
            TopGunMessage::SearchUnsub {
                payload: SearchUnsubPayload {
                    subscription_id: "s-1".to_string(),
                },
            },
            hybrid_live,
            TopGunMessage::HybridSearchUnsub {
                payload: HybridSearchUnsubPayload {
                    subscription_id: "s-3".to_string(),
                },
            },
        ];
        let inner: Vec<Vec<u8>> = ordered.iter().map(inner_body).collect();
        let envelope = batch_of(&inner);
        let Ok(TopGunMessage::Batch(envelope)) = rmp_serde::from_slice(&envelope) else {
            unreachable!()
        };
        assert_eq!(
            InboundFrame::Envelope(UnpackedEnvelope::unpack(&envelope.data)).query_messages(),
            4
        );
        for msg in [once, hybrid_once] {
            assert_eq!(InboundFrame::Message(msg).query_messages(), 0);
        }

        let fx = subscribe_fixture(ServerConfig::default(), |svc| svc, None);
        let _taken = Arc::clone(&fx.slots)
            .try_acquire_many_owned(u32::try_from(SUBSCRIBE_SLOTS_PER_CONNECTION).expect("fits"))
            .expect("every slot is free");
        for msg in ordered {
            assert_eq!(
                InboundFrame::Message(msg.clone()).query_messages(),
                1,
                "{msg:?}"
            );
            tokio::time::timeout(Duration::from_secs(2), fx.send(msg))
                .await
                .expect("dispatched with every slot taken");
        }
    }

    /// TG-LIVE-006: a frame that is too deep or malformed is not read a second
    /// time, and one of another type, or without a query id, names no query:
    /// none gets a frame, top-level or inside a `BATCH`.
    #[test]
    fn what_names_no_query_gets_no_frame() {
        on_socket_server(
            |svc| svc,
            |server| async move {
                let (mut sink, mut rx) = read_frames(server.client);
                let mut deep = predicate("contains", "x");
                for _ in 0..300 {
                    deep = object(&[
                        ("op", "not".into()),
                        ("children", rmpv::Value::Array(vec![deep])),
                    ]);
                }
                let mut cut = raw_query("QUERY_SUB", "cut", true, predicate("contains", "x"));
                cut.truncate(cut.len() - 3);
                let mut nameless = Vec::new();
                rmpv::encode::write_value(
                    &mut nameless,
                    &object(&[("type", "QUERY_SUB".into()), ("payload", object(&[]))]),
                )
                .expect("encodes");
                let frames = [
                    raw_query("QUERY_SUB", "deep", true, deep),
                    cut,
                    raw_query("NO_SUCH_TYPE", "other", true, predicate("contains", "x")),
                    raw_query("SEARCH_SUB", "search", true, predicate("contains", "x")),
                    nameless,
                ];
                for frame in &frames {
                    send_bytes(&mut sink, frame.clone()).await;
                }
                send_bytes(&mut sink, batch_of(&frames)).await;
                send_frame(&mut sink, &ping()).await;
                let first = rx.recv().await;
                assert!(matches!(first, Some(TopGunMessage::Pong(_))), "{first:?}");
                stays_quiet(&mut rx).await;
                assert_eq!(rendered(&server.render, UNREADABLE), Some(0.0));
            },
        );
    }

    /// TG-RATE-001: over its budget, a `QUERY_SUB` the server cannot read is
    /// answered with the 429 alone, top-level and inside a `BATCH`.
    #[test]
    fn an_unreadable_query_sub_over_the_budget_gets_the_back_off_alone() {
        for op in ["contains", "regex"] {
            let frame = raw_query("QUERY_SUB", "q", true, predicate(op, "a(?=b)"));
            for frame in [batch_of(std::slice::from_ref(&frame)), frame] {
                let budgets = Arc::new(SubjectBudgets::new(1, TOKENS));
                let budget = budgets.handle(&CallerKeys::for_caller(None, None));
                on_socket_server_with(
                    |svc| svc,
                    false,
                    budgets,
                    |server| async move {
                        let (mut sink, mut rx) = read_frames(server.client);
                        assert!(matches!(budget.charge(TOKENS), Charge::Allowed));
                        send_bytes(&mut sink, frame).await;
                        let first = rx.recv().await;
                        assert!(
                            matches!(&first, Some(TopGunMessage::Error { payload })
                                if payload.code == 429),
                            "{first:?}"
                        );
                        stays_quiet(&mut rx).await;
                    },
                );
            }
        }
    }

    /// TG-PRED-001: a pattern that only stands for a text is served whatever its
    /// length; compiled, this one is over the engine's size limit.
    #[test]
    fn a_long_literal_pattern_is_served() {
        on_socket_server(
            |svc| svc,
            |server| async move {
                let (mut sink, mut rx) = read_frames(server.client);
                let long = r"ab\.\*".repeat(500_000 / 6);
                assert!(regex::Regex::new(&long).is_err(), "it does not compile");
                let frame = raw_query("QUERY_SUB", "long", true, predicate("regex", &long));
                send_bytes(&mut sink, frame).await;
                let first = rx.recv().await;
                assert!(
                    matches!(&first, Some(TopGunMessage::QueryResp(resp))
                        if resp.payload.query_id == "long" && resp.payload.code.is_none()),
                    "{first:?}"
                );
            },
        );
    }

    /// TG-LIVE-006: a query sent after one with as many large regular
    /// expressions as it may have is answered before those are all compiled, whatever a
    /// compilation costs: they are the subscribe task's work, which lets others
    /// run after each, and not the global worker's. The last one is bad, so in
    /// the worker the refusal would go out before the other query is read.
    #[test]
    fn a_query_is_served_while_the_patterns_of_another_are_compiled() {
        on_socket_server(
            |svc| svc,
            |server| async move {
                let (mut sink, mut rx) = read_frames(server.client);
                // Each different, and small enough for its share of the limit.
                let mut children = vec![predicate("regex", "a(?=b)")];
                children.extend((0..31).map(|n| predicate("regex", &format!(r"\w+{n}"))));
                let many = object(&[("op", "or".into()), ("children", children.into())]);
                send_bytes(&mut sink, raw_query("QUERY_SUB", "many", false, many)).await;
                send_frame(&mut sink, &query_sub("other", "m", true, None)).await;

                let mut seen = Vec::new();
                collect_until(&mut rx, &mut seen, Duration::from_secs(60), |seen| {
                    seen.len() == 2
                })
                .await;
                assert_eq!(answers(&seen, "other", None), 1, "{seen:?}");
                assert_eq!(answers(&seen, "many", Some(QUERY_FAILED)), 1, "{seen:?}");
                assert_eq!(
                    answers(&seen[..1], "other", None),
                    1,
                    "the other query is served first: {seen:?}"
                );
            },
        );
    }

    // -----------------------------------------------------------------------
    // A connection's QUERY_SUB and QUERY_UNSUB reach the global worker in the
    // order sent (TG-LIVE-006)
    // -----------------------------------------------------------------------

    fn query_unsub(query_id: &str) -> TopGunMessage {
        TopGunMessage::QueryUnsub(topgun_core::messages::QueryUnsubMessage {
            payload: topgun_core::messages::QueryUnsubPayload {
                query_id: query_id.to_string(),
            },
        })
    }

    /// The log entry of a `kind` operation of `query_id` put into the global
    /// worker's inbox.
    fn global(kind: EnqueueKind, query_id: &str) -> EnqueueRecord {
        EnqueueRecord {
            kind,
            query_id: Some(query_id.to_string()),
            target: EnqueueTarget::Global,
        }
    }

    /// How long a test lets the read loop go on while an operation is held at
    /// the enqueue seam: once the frame behind the held one is in the inbox,
    /// or after this, whichever comes first.
    const OVERTAKE_WINDOW: Duration = Duration::from_millis(300);

    /// TG-LIVE-006: a `QUERY_UNSUB` in the frame after its `QUERY_SUB` reaches
    /// the global worker after it, both of one id routed to the global worker,
    /// so the subscribe ends with nothing reserved or registered.
    #[test]
    fn a_query_unsub_in_the_next_frame_reaches_the_worker_after_its_subscribe() {
        on_socket_server(
            |svc| svc,
            |server| async move {
                let SocketServer {
                    svc,
                    query_registry,
                    conn,
                    client,
                    dispatcher,
                    ..
                } = server;
                let (mut sink, _frames) = read_frames(client);
                let end = svc.test_tail_end(conn, "q");
                let hold = dispatcher.test_hold_enqueue(EnqueueKind::QuerySub, Some("q"));
                send_frame(&mut sink, &query_sub("q", "m", false, None)).await;
                send_frame(&mut sink, &query_unsub("q")).await;
                eventually(OVERTAKE_WINDOW, || {
                    dispatcher
                        .test_enqueue_log()
                        .iter()
                        .any(|record| record.kind == EnqueueKind::QueryUnsub)
                })
                .await;
                hold.release();
                assert!(
                    eventually(Duration::from_secs(2), || {
                        dispatcher.test_enqueue_log().len() == 2
                    })
                    .await,
                    "both messages are enqueued: {:?}",
                    dispatcher.test_enqueue_log()
                );
                end.ended().await;

                let log = dispatcher.test_enqueue_log();
                let reserved = query_registry.is_reserved("m", conn, "q");
                let registered = query_registry.get_subscription("m", conn, "q").is_some();
                assert!(
                    log == vec![
                        global(EnqueueKind::QuerySub, "q"),
                        global(EnqueueKind::QueryUnsub, "q"),
                    ] && !reserved
                        && !registered,
                    "the subscribe reaches the global worker before its unsubscribe, which \
                     leaves nothing behind: log {log:?}, reserved {reserved}, registered \
                     {registered}"
                );
            },
        );
    }

    /// TG-LIVE-006: a `QUERY_SUB` in the frame after a `QUERY_UNSUB` of the
    /// same id reaches the global worker after it, so the unsubscribe cannot
    /// remove the new subscription.
    #[test]
    fn a_query_sub_after_an_unsub_of_the_same_id_is_not_removed_by_it() {
        on_socket_server(
            |svc| svc,
            |server| async move {
                let SocketServer {
                    svc,
                    query_registry,
                    conn,
                    client,
                    dispatcher,
                    ..
                } = server;
                let (mut sink, mut rx) = read_frames(client);
                let first = svc.test_tail_end(conn, "q");
                send_frame(&mut sink, &query_sub("q", "m", false, None)).await;
                let mut seen = Vec::new();
                assert!(
                    collect_until(&mut rx, &mut seen, Duration::from_secs(2), |seen| {
                        answers(seen, "q", None) == 1
                    })
                    .await,
                    "`q` gets its snapshot: {seen:?}"
                );
                first.ended().await;
                assert!(
                    query_registry.get_subscription("m", conn, "q").is_some(),
                    "`q` is registered"
                );
                let before = dispatcher.test_enqueue_log().len();

                let second = svc.test_tail_end(conn, "q");
                let hold = dispatcher.test_hold_enqueue(EnqueueKind::QueryUnsub, Some("q"));
                send_frame(&mut sink, &query_unsub("q")).await;
                send_frame(&mut sink, &query_sub("q", "m", false, None)).await;
                eventually(OVERTAKE_WINDOW, || {
                    dispatcher.test_enqueue_log()[before..]
                        .iter()
                        .any(|record| record.kind == EnqueueKind::QuerySub)
                })
                .await;
                hold.release();
                assert!(
                    eventually(Duration::from_secs(2), || {
                        dispatcher.test_enqueue_log().len() == before + 2
                    })
                    .await,
                    "both messages are enqueued: {:?}",
                    dispatcher.test_enqueue_log()
                );
                second.ended().await;

                let log = dispatcher.test_enqueue_log().split_off(before);
                let registered = query_registry.get_subscription("m", conn, "q").is_some();
                assert!(
                    log == vec![
                        global(EnqueueKind::QueryUnsub, "q"),
                        global(EnqueueKind::QuerySub, "q"),
                    ] && registered,
                    "the unsubscribe reaches the global worker before the new subscribe, \
                     which stays registered: log {log:?}, registered {registered}"
                );
            },
        );
    }

    /// TG-LIVE-006: a frame's `QUERY_SUB` or `QUERY_UNSUB` wakes the read loop
    /// once it is enqueued or refused, not when the frame's dispatch task ends,
    /// and a `QUERY_UNSUB` takes no subscribe slot.
    ///
    /// (a) With the global inbox full, an envelope `[QUERY_SUB q, PING]` whose
    /// `PING` is held at the enqueue seam: the refused `QUERY_SUB` lets the read
    /// loop read the next frame, `QUERY_UNSUB r`, which is refused with the
    /// generic 429 while the envelope's task still waits on the `PING`.
    ///
    /// (b) With every subscribe slot of the connection taken, a frame
    /// `QUERY_UNSUB r` handed to `dispatch_message` directly (not through the
    /// read loop) is enqueued and its frame admission ends.
    #[test]
    fn a_query_frame_wakes_the_read_loop_before_its_task_ends_and_an_unsub_takes_no_slot() {
        let _serial = slot_gauge_lock();
        a_refused_subscribe_wakes_the_read_loop_while_its_envelope_waits();
        an_unsub_is_enqueued_with_every_slot_taken();
    }

    /// An operation service of its own, for a test that classifies outside
    /// a fixture's.
    fn fresh_operation_service() -> OperationService {
        OperationService::new(
            Arc::new(parking_lot::Mutex::new(HLC::new(
                "seam-test-node".to_string(),
                Box::new(SystemClock),
            ))),
            Arc::new(ServerConfig::default()),
        )
    }

    /// Arm (a) of the test above.
    fn a_refused_subscribe_wakes_the_read_loop_while_its_envelope_waits() {
        on_socket_server_with(
            |svc| svc,
            true,
            AppState::op_budgets_for(&NetworkConfig::default()),
            |server| async move {
                let SocketServer {
                    client,
                    dispatcher,
                    parked_global,
                    ..
                } = server;
                let _parked_global = parked_global.expect("the global worker is parked");
                let filler = fresh_operation_service();
                let fill = || {
                    dispatcher.enqueue(
                        filler
                            .classify(ping(), None, CallerOrigin::Client)
                            .expect("a PING classifies"),
                    )
                };
                for _ in 0..1024 {
                    if fill().is_err() {
                        break;
                    }
                }
                assert!(
                    matches!(fill(), Err(OperationError::Overloaded)),
                    "the global inbox is full"
                );

                let (mut sink, mut rx) = read_frames(client);
                let hold = dispatcher.test_hold_enqueue(EnqueueKind::Ping, None);
                let envelope = TopGunMessage::Batch(envelope_declaring(
                    2,
                    &[
                        inner_body(&query_sub("q", "m", false, None)),
                        inner_body(&ping()),
                    ],
                ));
                send_frame(&mut sink, &envelope).await;
                send_frame(&mut sink, &query_unsub("r")).await;

                let overloaded = |frame: &TopGunMessage| {
                    matches!(frame, TopGunMessage::Error { payload }
                        if payload.code == 429
                            && payload.message == "server overloaded, try again later")
                };
                let mut seen = Vec::new();
                let answered = collect_until(&mut rx, &mut seen, Duration::from_secs(2), |seen| {
                    answers(seen, "q", None) == 1
                        && answers(seen, "q", Some(QUERY_SNAPSHOT_OVERFLOW)) == 1
                        && seen.iter().any(overloaded)
                })
                .await;
                assert!(
                    answered,
                    "(a) with the PING held, `q` gets its empty snapshot and overflow and \
                     `r` the 429: {seen:?}"
                );
                // The released PING meets the still-full inbox and gets a 429
                // of its own, so nothing is asserted after this.
                hold.release();
            },
        );
    }

    /// Arm (b) of the test above.
    fn an_unsub_is_enqueued_with_every_slot_taken() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(async {
                let fx = subscribe_fixture(ServerConfig::default(), |svc| svc, None);
                let taken = Arc::clone(&fx.slots)
                    .try_acquire_many_owned(
                        u32::try_from(SUBSCRIBE_SLOTS_PER_CONNECTION).expect("fits"),
                    )
                    .expect("every slot is free");
                let classify_svc = Arc::new(fresh_operation_service());
                let (done, admitted) = oneshot::channel();
                let dispatched = dispatch_message(
                    InboundFrame::Message(query_unsub("r")),
                    FrameConnection::of(&fx.conn),
                    Some(fold_principal()),
                    Some(classify_svc),
                    Some(Arc::clone(&fx.dispatcher)),
                    Some(FrameSubscribes {
                        slots: Arc::clone(&fx.slots),
                        remaining: 1,
                        done: Some(done),
                    }),
                );
                // A sent value and a dropped sender both end the admission.
                let ended = tokio::time::timeout(Duration::from_secs(2), async {
                    let ((), _) = tokio::join!(dispatched, admitted);
                })
                .await;
                assert!(
                    ended.is_ok(),
                    "(b) with every slot taken, the QUERY_UNSUB's admission ends and its \
                     dispatch returns"
                );
                assert!(
                    fx.dispatcher
                        .test_enqueue_log()
                        .contains(&global(EnqueueKind::QueryUnsub, "r")),
                    "(b) the QUERY_UNSUB is in the global inbox: {:?}",
                    fx.dispatcher.test_enqueue_log()
                );
                drop(taken);
            });
    }

    /// TG-LIVE-006: a client that closes its socket while its subscribe is held
    /// ends the subscribe's task: the connection is torn down and the task gauge
    /// is back to 0, without the hold being released.
    #[test]
    fn a_closed_socket_ends_its_held_subscribe() {
        on_socket_server(
            |svc| svc,
            |server| async move {
                let SocketServer {
                    svc,
                    registry,
                    query_registry,
                    conn,
                    mut client,
                    render,
                    ..
                } = server;
                let mut hold = svc.test_hold_after_scan("held");
                let end = svc.test_tail_end(conn, "held");
                send_frame(&mut client, &query_sub("held", "m", false, None)).await;
                hold.wait_reached().await;
                assert_eq!(rendered(&render, SUBSCRIBE_TASKS), Some(1.0));
                client.close(None).await.expect("close");

                // Ended by the read loop's exit, well before the writer's
                // 2 s join timeout would cancel the connection.
                let ended = tokio::time::timeout(Duration::from_secs(1), end.ended())
                    .await
                    .expect("the subscribe task ends within 1 s of the close");
                assert!(matches!(ended, TailEnd::Cancelled), "{ended:?}");
                assert_eq!(rendered(&render, SUBSCRIBE_TASKS), Some(0.0));
                let torn_down = tokio::time::timeout(Duration::from_secs(3), async {
                    while registry.get(conn).is_some() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await;
                assert!(torn_down.is_ok(), "the connection is torn down within 3 s");
                assert_eq!(query_registry.subscription_count(), 0);
                drop(hold);
            },
        );
    }

    /// The `QUERY_SUB`s of [`one_connection_burst_past_the_task_bound_gets_every_snapshot`].
    const BURST: usize = 300;

    /// TG-LIVE-006: one connection's burst of 300 `QUERY_SUB`s, past the node's
    /// bound of 256 subscribe tasks while the only scan permit is held, is
    /// served in full: past the connection's 32 slots its subscribes wait
    /// instead of being refused. Run with every `QUERY_SUB` live, and with `q0`
    /// live and the rest one-shot (the scan hold passes only for a live query).
    #[test]
    fn one_connection_burst_past_the_task_bound_gets_every_snapshot() {
        let _serial = slot_gauge_lock();
        let failures: Vec<String> = [false, true]
            .into_iter()
            .filter_map(|one_shot| burst_past_the_task_bound(one_shot).err())
            .collect();
        assert!(failures.is_empty(), "{}", failures.join("\n\n"));
    }

    /// One arm of [`one_connection_burst_past_the_task_bound_gets_every_snapshot`],
    /// with what went wrong as the error.
    fn burst_past_the_task_bound(one_shot: bool) -> Result<(), String> {
        let arm = if one_shot { "one-shot arm" } else { "live arm" };
        on_socket_server(
            |svc| svc.with_scan_permits(1),
            |server| async move {
                let SocketServer {
                    svc,
                    client,
                    render,
                    ..
                } = server;
                let (mut sink, mut rx) = read_frames(client);
                let mut hold = svc.test_hold_after_scan("q0");
                send_frame(&mut sink, &query_sub("q0", "m", false, None)).await;
                hold.wait_reached().await;
                let sender = tokio::spawn(async move {
                    for i in 1..BURST {
                        let msg = query_sub(&format!("q{i}"), "m", one_shot, None);
                        send_frame(&mut sink, &msg).await;
                    }
                    sink
                });

                // Released only once the server can make no further progress:
                // a `QUERY_SUB` waits for a slot and the read loop has stopped
                // reading, or every `QUERY_SUB` was admitted or refused.
                let stalled = eventually(Duration::from_secs(10), || {
                    let decided = rendered(&render, SUBSCRIBE_TASKS).unwrap_or(0.0)
                        + rendered(&render, OVERLOADED).unwrap_or(0.0);
                    rendered(&render, SLOT_WAITERS) == Some(1.0) || (decided - 300.0).abs() < 0.5
                })
                .await;
                if !stalled {
                    return Err(format!(
                        "{arm}: the release condition did not hold within 10 s:\n{}",
                        subscribe_series(&render)
                    ));
                }
                hold.release();

                let mut seen = Vec::new();
                let ids = |seen: &[TopGunMessage]| {
                    seen.iter()
                        .filter_map(|frame| match frame {
                            TopGunMessage::QueryResp(resp) => Some(resp.payload.query_id.clone()),
                            _ => None,
                        })
                        .collect::<BTreeSet<_>>()
                };
                let all_answered =
                    collect_until(&mut rx, &mut seen, Duration::from_secs(20), |seen| {
                        ids(seen).len() == BURST
                    })
                    .await;
                // A refused live subscribe's overflow follows its empty snapshot.
                collect_until(&mut rx, &mut seen, Duration::from_millis(200), |_| false).await;
                let sent = tokio::time::timeout(Duration::from_secs(2), sender).await;
                let resps = seen
                    .iter()
                    .filter(|frame| matches!(frame, TopGunMessage::QueryResp(_)))
                    .count();
                let coded: Vec<String> = seen
                    .iter()
                    .filter_map(|frame| match frame {
                        TopGunMessage::QueryResp(resp)
                            if resp.payload.code.is_some() || resp.payload.error.is_some() =>
                        {
                            Some(format!("{} {:?}", resp.payload.query_id, resp.payload.code))
                        }
                        _ => None,
                    })
                    .collect();
                let overloaded = rendered(&render, OVERLOADED);
                if !all_answered
                    || !matches!(sent, Ok(Ok(_)))
                    || resps != BURST
                    || !coded.is_empty()
                    || overloaded.is_some_and(|n| n > 0.0)
                {
                    return Err(format!(
                        "{arm}: {resps} QUERY_RESP frames for {} of {BURST} ids (sender finished: \
                         {}); overloaded = {overloaded:?}; {} answered with a code or an error: \
                         {coded:?}",
                        ids(&seen).len(),
                        matches!(sent, Ok(Ok(_))),
                        coded.len()
                    ));
                }
                Ok(())
            },
        )
    }

    /// TG-LIVE-006: a frame read after one whose `QUERY_SUB` waits for a slot
    /// waits with it, a `PING` included, and is served once the `QUERY_SUB`
    /// holds its slot; for a top-level `QUERY_SUB` and for one inside a
    /// `BATCH` envelope.
    #[test]
    fn frames_behind_a_waiting_subscribe_wait_with_it() {
        let _serial = slot_gauge_lock();
        for enveloped in [false, true] {
            frames_behind_a_waiting_subscribe(enveloped);
        }
    }

    fn frames_behind_a_waiting_subscribe(enveloped: bool) {
        let arm = if enveloped {
            "envelope arm"
        } else {
            "top-level arm"
        };
        on_socket_server(
            |svc| svc.with_scan_permits(1),
            |server| async move {
                let SocketServer {
                    svc,
                    client,
                    render,
                    ..
                } = server;
                let (mut sink, mut rx) = read_frames(client);
                let mut hold = svc.test_hold_after_scan("q0");
                send_frame(&mut sink, &query_sub("q0", "m", false, None)).await;
                hold.wait_reached().await;
                // `q0` holds the first of the 32 slots; the 33rd waits.
                let last = if enveloped {
                    let bodies: Vec<Vec<u8>> = (1..=32)
                        .map(|i| inner_body(&query_sub(&format!("q{i}"), "m", false, None)))
                        .collect();
                    let envelope = TopGunMessage::Batch(envelope_declaring(32, &bodies));
                    send_frame(&mut sink, &envelope).await;
                    "q32"
                } else {
                    for i in 1..32 {
                        send_frame(&mut sink, &query_sub(&format!("q{i}"), "m", false, None)).await;
                    }
                    send_frame(&mut sink, &query_sub("late", "m", false, None)).await;
                    "late"
                };
                send_frame(&mut sink, &ping()).await;

                let waits = eventually(Duration::from_secs(2), || {
                    rendered(&render, SLOT_WAITERS) == Some(1.0)
                })
                .await;
                assert!(
                    waits,
                    "{arm}: `{last}` waits for a slot:\n{}",
                    subscribe_series(&render)
                );
                let mut seen = Vec::new();
                let pong = |seen: &[TopGunMessage]| {
                    seen.iter()
                        .any(|frame| matches!(frame, TopGunMessage::Pong(_)))
                };
                assert!(
                    !collect_until(&mut rx, &mut seen, Duration::from_millis(300), pong).await,
                    "{arm}: the PING is answered while `{last}` waits for a slot"
                );
                hold.release();
                assert!(
                    collect_until(&mut rx, &mut seen, Duration::from_secs(2), pong).await,
                    "{arm}: the PING is answered once `{last}` holds a slot"
                );
                assert!(
                    collect_until(&mut rx, &mut seen, Duration::from_secs(2), |seen| {
                        answers(seen, last, None) == 1
                    })
                    .await,
                    "{arm}: `{last}` gets its snapshot"
                );
            },
        );
    }

    /// TG-LIVE-006: a `QUERY_SUB` answered without a subscribe task — a live
    /// aggregate, an undecodable cursor, a refusal at the node's bound — gives
    /// its slot back, so a connection that sends more of them than it has
    /// slots is answered for each and then served.
    #[test]
    fn subscribes_answered_without_a_task_give_back_their_slot() {
        const GROUP: usize = 40;
        let _serial = slot_gauge_lock();
        on_socket_server(
            |svc| svc.with_scan_permits(1).with_subscribe_tasks_max(1),
            |server| async move {
                let SocketServer {
                    svc,
                    conn,
                    client,
                    render,
                    ..
                } = server;
                let (mut sink, mut rx) = read_frames(client);
                let mut seen = Vec::new();
                // A valid live subscribe is served, and its task has ended, so
                // the node's one task is free again.
                macro_rules! served {
                    ($id:expr) => {{
                        let end = svc.test_tail_end(conn, $id);
                        send_frame(&mut sink, &query_sub($id, "m", false, None)).await;
                        let ended = tokio::time::timeout(Duration::from_secs(2), end.ended()).await;
                        assert!(
                            matches!(ended, Ok(TailEnd::Completed(Ok(_)))),
                            "`{}` is served: {ended:?}",
                            $id
                        );
                        assert!(
                            collect_until(&mut rx, &mut seen, Duration::from_secs(2), |seen| {
                                answers(seen, $id, None) == 1
                            })
                            .await,
                            "`{}` gets its snapshot",
                            $id
                        );
                    }};
                }
                macro_rules! answered {
                    ($prefix:expr, $code:expr, $what:expr) => {{
                        let all =
                            collect_until(&mut rx, &mut seen, Duration::from_secs(2), |seen| {
                                answers(seen, $prefix, Some($code)) == GROUP
                            })
                            .await;
                        assert!(
                            all,
                            "{GROUP} {} are answered {}: {} are:\n{}",
                            $what,
                            $code,
                            answers(&seen, $prefix, Some($code)),
                            subscribe_series(&render)
                        );
                    }};
                }

                for i in 0..GROUP {
                    let TopGunMessage::QuerySub(mut sub) =
                        query_sub(&format!("agg{i}"), "m", false, None)
                    else {
                        unreachable!()
                    };
                    sub.payload.query.group_by = Some(vec!["category".to_string()]);
                    send_frame(&mut sink, &TopGunMessage::QuerySub(sub)).await;
                }
                answered!("agg", QUERY_LIVE_AGGREGATE_UNSUPPORTED, "live aggregates");
                served!("v1");

                for i in 0..GROUP {
                    let msg = query_sub(&format!("cur{i}"), "m", false, Some("not-a-cursor"));
                    send_frame(&mut sink, &msg).await;
                }
                answered!("cur", QUERY_FAILED, "undecodable cursors");
                served!("v2");

                let mut hold = svc.test_hold_after_scan("q0");
                let q0_end = svc.test_tail_end(conn, "q0");
                send_frame(&mut sink, &query_sub("q0", "m", false, None)).await;
                hold.wait_reached().await;
                for i in 0..GROUP {
                    send_frame(&mut sink, &query_sub(&format!("over{i}"), "m", false, None)).await;
                }
                answered!(
                    "over",
                    QUERY_SNAPSHOT_OVERFLOW,
                    "refusals at the node bound"
                );
                hold.release();
                let ended = tokio::time::timeout(Duration::from_secs(2), q0_end.ended()).await;
                assert!(matches!(ended, Ok(TailEnd::Completed(Ok(_)))), "{ended:?}");
                served!("v3");
            },
        );
    }

    /// TG-LIVE-006: a `QUERY_SUB` waiting for a slot when its connection ends
    /// is dropped without being admitted, and the slot gauges and the task
    /// gauge are back to 0; while it waited, its wait's age was published.
    #[test]
    fn a_subscribe_waiting_for_a_slot_is_dropped_when_its_connection_ends() {
        let _serial = slot_gauge_lock();
        on_socket_server(
            |svc| svc.with_scan_permits(1),
            |server| async move {
                let SocketServer {
                    svc,
                    registry,
                    query_registry,
                    conn,
                    client,
                    render,
                    ..
                } = server;
                let (mut sink, _frames) = read_frames(client);
                let mut hold = svc.test_hold_after_scan("q0");
                send_frame(&mut sink, &query_sub("q0", "m", false, None)).await;
                hold.wait_reached().await;
                for i in 1..32 {
                    send_frame(&mut sink, &query_sub(&format!("q{i}"), "m", false, None)).await;
                }
                let mut late_end = svc.test_tail_end(conn, "late");
                send_frame(&mut sink, &query_sub("late", "m", false, None)).await;
                let waits = eventually(Duration::from_secs(2), || {
                    rendered(&render, SLOT_WAITERS) == Some(1.0)
                })
                .await;
                assert!(
                    waits,
                    "`late` waits for a slot:\n{}",
                    subscribe_series(&render)
                );
                let aged = eventually(Duration::from_millis(2500), || {
                    rendered(&render, SLOT_OLDEST_WAIT).is_some_and(|age| age >= 1.0)
                })
                .await;
                assert!(
                    aged,
                    "the oldest slot wait is published at 1 s or more:\n{}",
                    subscribe_series(&render)
                );

                registry
                    .get(conn)
                    .expect("the connection is registered")
                    .cancel
                    .cancel();
                // The teardown waits up to 2 s for the writer, whose channel
                // the registered handle keeps open until it is removed.
                assert!(
                    eventually(Duration::from_secs(3), || registry.get(conn).is_none()).await,
                    "the connection leaves the registry within 3 s"
                );
                tokio::time::sleep(Duration::from_millis(500)).await;
                assert!(!late_end.is_ended(), "`late` was admitted");
                assert!(!query_registry.is_reserved("m", conn, "late"));
                let back = eventually(Duration::from_secs(2), || {
                    rendered(&render, SLOT_WAITERS) == Some(0.0)
                        && rendered(&render, SLOT_OLDEST_WAIT) == Some(0.0)
                        && rendered(&render, SUBSCRIBE_TASKS) == Some(0.0)
                })
                .await;
                assert!(
                    back,
                    "the slot and task gauges are back to 0:\n{}",
                    subscribe_series(&render)
                );
                drop(hold);
            },
        );
    }

    /// An `OP_BATCH` inside an envelope reaches the domain service labelled
    /// with its keys' partitions, one sub-batch per partition (TG-DISP-001).
    ///
    /// A batch labelled with no partition runs whole on the worker that serves
    /// unpartitioned work, off the workers its keys belong to — which is what
    /// the split exists to prevent.
    #[tokio::test]
    async fn an_enveloped_op_batch_is_split_onto_its_keys_partition_workers() {
        let (key_a, key_b) = keys_in_two_partitions();
        let (partition_a, partition_b) = (hash_to_partition(&key_a), hash_to_partition(&key_b));
        // Without two partitions a batch that was not split would look the same
        // as one that was.
        assert_ne!(
            partition_a, partition_b,
            "precondition: the two keys are in different partitions"
        );
        let fx = build_fold_fixture(Vec::new(), None).await;
        let ops = vec![
            put_op("1301", FOLD_MAP, &key_a, allowed_fields("first")),
            put_op("1302", FOLD_MAP, &key_b, allowed_fields("second")),
        ];

        enveloped_frames(&fx, &[op_batch_message(ops)]).await;

        let mut expected = vec![Some(partition_a), Some(partition_b)];
        expected.sort_unstable();
        assert_eq!(
            fx.received_partitions(),
            expected,
            "the service must be handed one sub-batch per partition of the batch's keys; \
             (partition, operation count) as received: {:?}",
            fx.received.lock()
        );
    }

    /// `frames` with the stamps of every `OP_ACK` taken out, beside the op ids
    /// each `OP_ACK` stamped, sorted. The server mints a stamp for every write
    /// it applies, so two runs of one write are answered with different stamps;
    /// everything else of their answers can be compared byte for byte.
    fn stamps_blanked(frames: &[Vec<u8>]) -> (Vec<Vec<u8>>, Vec<Vec<String>>) {
        let mut stamped = Vec::new();
        let blanked = frames
            .iter()
            .map(|bytes| match rmp_serde::from_slice(bytes) {
                Ok(TopGunMessage::OpAck(mut ack)) => {
                    let mut ids: Vec<String> = ack
                        .payload
                        .stamps
                        .take()
                        .unwrap_or_default()
                        .into_iter()
                        .map(|stamp| stamp.op_id)
                        .collect();
                    ids.sort_unstable();
                    stamped.push(ids);
                    rmp_serde::to_vec_named(&TopGunMessage::OpAck(ack)).expect("an ack encodes")
                }
                _ => bytes.clone(),
            })
            .collect();
        (blanked, stamped)
    }

    /// The ids every `OP_ACK` among `frames` names in `results`, sorted, one
    /// list per acknowledgement: what its stamps must name when every
    /// operation of the batch is an LWW write.
    fn accepted_ids_per_ack(frames: &[Vec<u8>]) -> Vec<Vec<String>> {
        ack_payloads(&decode_frames(frames))
            .iter()
            .map(|ack| {
                let mut ids: Vec<String> = ack
                    .results
                    .iter()
                    .flatten()
                    .map(|result| result.op_id.clone())
                    .collect();
                ids.sort_unstable();
                ids
            })
            .collect()
    }

    /// A batch with one refused operation is answered with the same bytes inside
    /// an envelope as on its own, and applies the same operations.
    /// The stamps the server minted differ between the two runs, so they are
    /// compared by the operations they name.
    ///
    /// The refusal comes from the real Authorization middleware. It evaluates
    /// whatever it is handed as a unit, so a batch that reaches it whole is
    /// refused whole: nothing is stored and no operation is named.
    #[tokio::test]
    async fn an_enveloped_op_batch_refusal_is_answered_like_a_top_level_one() {
        // One partition, so the frames do not depend on the order two
        // sub-batches happened to finish in.
        let keys = keys_in_one_partition(3);
        let ops = || {
            vec![
                put_op("1401", FOLD_MAP, &keys[0], allowed_fields("first")),
                put_op("1402", FOLD_MAP, &keys[1], blocked_fields()),
                put_op("1403", FOLD_MAP, &keys[2], allowed_fields("third")),
            ]
        };

        let top_level_fx = build_fold_fixture(deny_blocked_records(), None).await;
        let top_level = top_level_frames(&top_level_fx, op_batch_message(ops())).await;
        // An empty top-level answer would make "the frames are equal" true for
        // an envelope that answers nothing.
        let top_level_msgs = decode_frames(&top_level);
        assert_eq!(
            rejections(&top_level_msgs).len(),
            1,
            "precondition: the top-level batch names its refused operation, got {top_level_msgs:?}"
        );
        assert!(
            ack_payloads(&top_level_msgs)
                .iter()
                .any(|ack| ack.results.is_some()),
            "precondition: the top-level batch acknowledges its accepted operations by id, \
             got {top_level_msgs:?}"
        );
        assert_eq!(
            stamps_blanked(&top_level).1,
            accepted_ids_per_ack(&top_level),
            "precondition: the top-level ack stamps exactly its accepted operations"
        );

        let enveloped_fx = build_fold_fixture(deny_blocked_records(), None).await;
        let enveloped = enveloped_frames(&enveloped_fx, &[op_batch_message(ops())]).await;

        assert_eq!(
            (
                stamps_blanked(&enveloped) == stamps_blanked(&top_level),
                enveloped_fx.holds(FOLD_MAP, &keys[0]).await,
                enveloped_fx.holds(FOLD_MAP, &keys[1]).await,
            ),
            (true, true, false),
            "(frames equal to the top-level ones, accepted operation stored, refused operation \
             stored); enveloped frames: {:?}",
            decode_frames(&enveloped)
        );
    }

    /// A message the server is too loaded to take is answered with the back-off
    /// error whether it arrived on its own or inside an envelope (TG-DISP-001).
    ///
    /// The overload is staged at the service because the answer is decided by
    /// the error value, not by who raised it. The single write is the case that
    /// takes the generic classify-and-dispatch route; the batch is answered by
    /// the batch path itself and is here so that neither route goes silent.
    #[tokio::test]
    async fn an_overloaded_inner_message_is_answered_with_a_back_off_frame() {
        let shed_key = "envelope-shed-key".to_string();
        let fx = build_fold_fixture_shedding(Vec::new(), None, Some(shed_key.clone())).await;
        let write = |op_id: &str| put_op(op_id, FOLD_MAP, &shed_key, allowed_fields("shed"));

        let top_level_client_op = top_level_frames(&fx, client_op_message(write("1501"))).await;
        let enveloped_client_op = enveloped_frames(&fx, &[client_op_message(write("1502"))]).await;
        let enveloped_op_batch =
            enveloped_frames(&fx, &[op_batch_message(vec![write("1503")])]).await;

        let back_off = || vec!["429".to_string()];
        assert_eq!(
            (
                error_codes(&top_level_client_op),
                error_codes(&enveloped_client_op),
                error_codes(&enveloped_op_batch),
            ),
            (back_off(), back_off(), back_off()),
            "(top-level CLIENT_OP, enveloped CLIENT_OP, enveloped OP_BATCH): each must be \
             answered with exactly one ERROR frame carrying code 429"
        );
    }

    /// Allow a write to `FOLD_MAP` only when the record names the writer as its
    /// owner, so the same batch is answered differently for two principals.
    fn allow_own_records() -> Vec<PermissionPolicy> {
        vec![PermissionPolicy {
            id: "allow-own-notes".to_string(),
            map_pattern: FOLD_MAP.to_string(),
            key_pattern: None,
            action: PermissionAction::Write,
            effect: PolicyEffect::Allow,
            condition: Some(
                parse_permission_expr("auth.id == data.ownerId").expect("owner condition parses"),
            ),
        }]
    }

    /// A record whose owner is `owner_id`.
    fn owned_fields(owner_id: &str) -> Vec<(&'static str, rmpv::Value)> {
        vec![("ownerId", rmpv::Value::String(owner_id.into()))]
    }

    /// A message inside an envelope is authorized as the connection's own
    /// principal, exactly as the same message is on its own (TG-DISP-001).
    ///
    /// The policy admits a write only for the principal its record names, so the
    /// answer to one batch differs between two principals. An envelope that
    /// handed its inner messages on under any other identity — or under none —
    /// would answer at least one of them differently from the top-level path.
    #[tokio::test]
    async fn an_enveloped_message_is_authorized_as_the_connections_principal() {
        let first = fold_principal();
        let second = Principal {
            id: "writer-2".to_string(),
            roles: vec!["user".to_string()],
            tenant: None,
            kind: PrincipalKind::User,
        };
        // One partition, so the frames do not depend on the order two
        // sub-batches happened to finish in.
        let keys = keys_in_one_partition(3);
        let ops = || {
            vec![
                put_op("1701", FOLD_MAP, &keys[0], owned_fields(&first.id)),
                put_op("1702", FOLD_MAP, &keys[1], owned_fields(&second.id)),
                put_op("1703", FOLD_MAP, &keys[2], owned_fields(&first.id)),
            ]
        };

        let top_level_fx_first = build_fold_fixture(allow_own_records(), None).await;
        let top_level_first =
            top_level_frames_as(&top_level_fx_first, first.clone(), op_batch_message(ops())).await;
        let top_level_fx_second = build_fold_fixture(allow_own_records(), None).await;
        let top_level_second = top_level_frames_as(
            &top_level_fx_second,
            second.clone(),
            op_batch_message(ops()),
        )
        .await;
        // If the two principals were answered alike, an envelope that dropped
        // or swapped the principal would be answered alike too.
        let (first_msgs, second_msgs) = (
            decode_frames(&top_level_first),
            decode_frames(&top_level_second),
        );
        assert_eq!(
            (
                rejections(&first_msgs).len(),
                rejections(&second_msgs).len(),
                ack_payloads(&first_msgs).len(),
                ack_payloads(&second_msgs).len(),
                stamps_blanked(&top_level_first) == stamps_blanked(&top_level_second),
            ),
            (1, 2, 1, 1, false),
            "precondition: (refusals for the first principal, for the second, acknowledgements \
             for the first, for the second, both answered with the same bytes); \
             first: {first_msgs:?}, second: {second_msgs:?}"
        );
        for frames in [&top_level_first, &top_level_second] {
            assert_eq!(
                stamps_blanked(frames).1,
                accepted_ids_per_ack(frames),
                "precondition: each top-level ack stamps exactly its accepted operations"
            );
        }

        let enveloped_fx_first = build_fold_fixture(allow_own_records(), None).await;
        let enveloped_first = enveloped_frames_as(
            &enveloped_fx_first,
            first.clone(),
            &[op_batch_message(ops())],
        )
        .await;
        let enveloped_fx_second = build_fold_fixture(allow_own_records(), None).await;
        let enveloped_second = enveloped_frames_as(
            &enveloped_fx_second,
            second.clone(),
            &[op_batch_message(ops())],
        )
        .await;

        assert_eq!(
            (
                stamps_blanked(&enveloped_first) == stamps_blanked(&top_level_first),
                stamps_blanked(&enveloped_second) == stamps_blanked(&top_level_second),
                enveloped_fx_first.holds(FOLD_MAP, &keys[0]).await,
                enveloped_fx_first.holds(FOLD_MAP, &keys[1]).await,
                enveloped_fx_second.holds(FOLD_MAP, &keys[0]).await,
                enveloped_fx_second.holds(FOLD_MAP, &keys[1]).await,
            ),
            (true, true, true, false, false, true),
            "(first principal's enveloped frames equal its top-level ones, the second's equal \
             its own, first principal: own record stored, the other's record stored, second \
             principal: the other's record stored, own record stored); \
             enveloped as the first: {:?}, enveloped as the second: {:?}",
            decode_frames(&enveloped_first),
            decode_frames(&enveloped_second)
        );
    }

    /// What one path did with two single writes: the frames each was answered
    /// with (stamps blanked, see [`stamps_blanked`]), whether the first kept the
    /// stamp its client sent, and whether the second was stored.
    type SingleWriteOutcome = (
        (Vec<Vec<u8>>, Vec<Vec<String>>),
        bool,
        (Vec<Vec<u8>>, Vec<Vec<String>>),
        bool,
    );

    /// A single write inside an envelope is handled as a write from the
    /// connection it arrived on, exactly as the same write is on its own
    /// (TG-DISP-001).
    ///
    /// The domain service takes a write that names no connection for a trusted
    /// internal call: it keeps the caller's stamp and skips the schema check.
    /// So two effects tell whether the connection was named — a valid write is
    /// stored under a stamp the server minted, and a write the map's schema
    /// rejects is neither acknowledged nor stored.
    #[tokio::test]
    async fn an_enveloped_single_write_is_handled_as_its_connections_write() {
        let valid_key = "envelope-conn-valid";
        let invalid_key = "envelope-conn-invalid";
        let valid = || {
            client_op_message(put_op(
                "1801",
                TYPED_MAP,
                valid_key,
                allowed_fields("named"),
            ))
        };
        // No `name`, which the schema requires.
        let invalid = || {
            client_op_message(put_op(
                "1802",
                TYPED_MAP,
                invalid_key,
                vec![("title", rmpv::Value::String("unnamed".into()))],
            ))
        };
        let client_stamp = match valid() {
            TopGunMessage::ClientOp(msg) => {
                msg.payload
                    .record
                    .flatten()
                    .expect("the write carries a record")
                    .timestamp
            }
            other => panic!("expected a CLIENT_OP, got {other:?}"),
        };
        let schema = || Some((TYPED_MAP, required_name_schema()));

        let top_level_fx = build_fold_fixture(Vec::new(), schema()).await;
        let top_level: SingleWriteOutcome = (
            stamps_blanked(&top_level_frames(&top_level_fx, valid()).await),
            top_level_fx.stored_stamp(TYPED_MAP, valid_key).await == Some(client_stamp.clone()),
            stamps_blanked(&top_level_frames(&top_level_fx, invalid()).await),
            top_level_fx.holds(TYPED_MAP, invalid_key).await,
        );
        // Each element is one the envelope could match by doing nothing, or by
        // doing the trusted thing, unless the top-level path is shown to do the
        // opposite.
        assert_eq!(
            (
                ack_payloads(&decode_frames(&top_level.0 .0)).len(),
                top_level.0 .1.clone(),
                top_level_fx
                    .stored_stamp(TYPED_MAP, valid_key)
                    .await
                    .is_some(),
                top_level.1,
                top_level.2 .0.len(),
                top_level.3,
            ),
            (1, vec![vec!["1801".to_string()]], true, false, 0, false),
            "precondition, top-level: (acknowledgements of the valid write, the ops its ack \
             stamped, valid write stored, stored under the client's stamp, frames for the \
             schema-invalid write, schema-invalid write stored)"
        );

        let enveloped_fx = build_fold_fixture(Vec::new(), schema()).await;
        let enveloped: SingleWriteOutcome = (
            stamps_blanked(&enveloped_frames(&enveloped_fx, &[valid()]).await),
            enveloped_fx.stored_stamp(TYPED_MAP, valid_key).await == Some(client_stamp),
            stamps_blanked(&enveloped_frames(&enveloped_fx, &[invalid()]).await),
            enveloped_fx.holds(TYPED_MAP, invalid_key).await,
        );

        assert_eq!(
            enveloped,
            top_level,
            "(frames for the valid write, valid write stored under the client's stamp, frames \
             for the schema-invalid write, schema-invalid write stored) — enveloped on the left, \
             top-level on the right; enveloped frames decoded: {:?} and {:?}",
            decode_frames(&enveloped.0 .0),
            decode_frames(&enveloped.2 .0)
        );
    }

    // -----------------------------------------------------------------------
    // What an envelope costs, and that the cost is of the messages dispatched
    // (TG-RATE-001)
    // -----------------------------------------------------------------------

    /// An `OP_BATCH` of `n` default operations, for the tests that only cost a
    /// message and never dispatch it.
    fn costed_op_batch(n: usize) -> TopGunMessage {
        TopGunMessage::OpBatch(OpBatchMessage {
            payload: OpBatchPayload {
                ops: vec![ClientOp::default(); n],
                ..Default::default()
            },
        })
    }

    fn costed_ping() -> TopGunMessage {
        TopGunMessage::Ping(topgun_core::messages::PingData { timestamp: 0 })
    }

    /// The bytes of one inner message, before framing.
    fn inner_body(msg: &TopGunMessage) -> Vec<u8> {
        rmp_serde::to_vec_named(msg).expect("inner message serializes")
    }

    /// An envelope whose items are `bodies`, each framed, declaring `count`.
    ///
    /// The declared count is a parameter so a test can make it lie: the
    /// unpacker is handed `data` alone and has no way to read it.
    fn envelope_declaring(count: u32, bodies: &[Vec<u8>]) -> BatchMessage {
        let mut data = Vec::new();
        for body in bodies {
            data.extend_from_slice(&frame_inner_item(body));
        }
        BatchMessage { count, data }
    }

    /// The messages an unpacked envelope holds; none for an over-cap one.
    fn held_messages(envelope: &UnpackedEnvelope) -> Vec<TopGunMessage> {
        match envelope {
            UnpackedEnvelope::OverCap { .. } => Vec::new(),
            UnpackedEnvelope::Unpacked { messages, .. } => {
                messages.iter().flatten().cloned().collect()
            }
        }
    }

    /// Hands an unpacked envelope to dispatch and returns the frames it queued.
    async fn dispatched_envelope_frames(
        fx: &FoldFixture,
        envelope: UnpackedEnvelope,
    ) -> Vec<Vec<u8>> {
        let (tx, rx) = mpsc::channel(64);
        dispatch_envelope(
            envelope,
            &FrameConnection::test(fx.conn_id, &tx),
            Some(fold_principal()),
            &fx.classify_svc,
            &fx.dispatcher,
            None,
        )
        .await;
        queued_frames(tx, rx).await
    }

    /// `n` storable writes on `FOLD_MAP` with keys `{prefix}-0 .. {prefix}-{n-1}`.
    fn storable_ops(prefix: &str, n: usize) -> Vec<ClientOp> {
        (0..n)
            .map(|i| {
                put_op(
                    &format!("{prefix}-op-{i}"),
                    FOLD_MAP,
                    &format!("{prefix}-{i}"),
                    allowed_fields("costed"),
                )
            })
            .collect()
    }

    /// An `OP_BATCH` inside an envelope costs its operations, and an envelope
    /// costs the sum of what its messages cost.
    #[test]
    fn an_enveloped_op_batch_costs_its_operation_count() {
        let one_batch = envelope_declaring(1, &[inner_body(&costed_op_batch(7))]);
        assert_eq!(
            UnpackedEnvelope::unpack(&one_batch.data).cost(),
            7,
            "an envelope holding one OP_BATCH of 7 operations"
        );

        // 3 + 1 + 1 (an empty batch still costs a token) + 1.
        let mixed = envelope_declaring(
            4,
            &[
                inner_body(&costed_op_batch(3)),
                inner_body(&client_op_message(ClientOp::default())),
                inner_body(&costed_op_batch(0)),
                inner_body(&costed_ping()),
            ],
        );
        assert_eq!(
            UnpackedEnvelope::unpack(&mixed.data).cost(),
            6,
            "an envelope holding OP_BATCH(3), CLIENT_OP, OP_BATCH(0), PING"
        );
    }

    /// One generated item of an envelope.
    #[derive(Debug, Clone)]
    enum GeneratedItem {
        OpBatch(usize),
        ClientOp,
        Ping,
        /// A nested envelope holding one `OP_BATCH` of three operations.
        NestedEnvelope,
        /// A framed item with no body: it does not decode.
        EmptyBody,
        /// The single byte `0xc1`, which `MsgPack` reserves: it does not decode.
        ReservedByte,
    }

    impl GeneratedItem {
        /// The message this item decodes to, if it decodes.
        fn message(&self) -> Option<TopGunMessage> {
            match self {
                Self::OpBatch(n) => Some(costed_op_batch(*n)),
                Self::ClientOp => Some(client_op_message(ClientOp::default())),
                Self::Ping => Some(costed_ping()),
                Self::NestedEnvelope => Some(TopGunMessage::Batch(envelope_declaring(
                    1,
                    &[inner_body(&costed_op_batch(3))],
                ))),
                Self::EmptyBody | Self::ReservedByte => None,
            }
        }

        fn body(&self) -> Vec<u8> {
            match self {
                Self::EmptyBody => Vec::new(),
                Self::ReservedByte => vec![0xc1],
                decodable => inner_body(&decodable.message().expect("the item decodes")),
            }
        }

        /// What the item costs sent on its own; an item that does not decode
        /// costs one token.
        fn expected_cost(&self) -> u32 {
            match self {
                Self::OpBatch(n) => u32::try_from((*n).max(1)).expect("a small count"),
                _ => 1,
            }
        }
    }

    /// Client operations a held message hands to dispatch: a nested envelope
    /// is refused and hands none.
    fn dispatched_units(msg: &TopGunMessage) -> u32 {
        match msg {
            TopGunMessage::OpBatch(batch) => {
                u32::try_from(batch.payload.ops.len()).expect("a small count")
            }
            TopGunMessage::Batch(_) => 0,
            _ => 1,
        }
    }

    /// An envelope costs what its items would cost on their own, holds exactly
    /// the items that decode, in order, and never costs less than the
    /// operations it holds — whatever the header declares and whether or not a
    /// truncated tail follows the last item.
    ///
    /// Run under a fixed generator so a verdict is reproducible.
    #[test]
    fn an_envelope_costs_what_its_messages_cost_on_their_own() {
        use proptest::prelude::*;
        use proptest::test_runner::{Config, RngAlgorithm, TestRng, TestRunner};

        let item = prop_oneof![
            prop_oneof![Just(0_usize), 1_usize..40].prop_map(GeneratedItem::OpBatch),
            Just(GeneratedItem::ClientOp),
            Just(GeneratedItem::Ping),
            Just(GeneratedItem::NestedEnvelope),
            Just(GeneratedItem::EmptyBody),
            Just(GeneratedItem::ReservedByte),
        ];
        // The tail, when present, is a length prefix cut short or a payload
        // shorter than its prefix says.
        let truncated_tail = proptest::option::of(prop_oneof![
            Just(vec![0_u8, 0]),
            Just(vec![0_u8, 0, 0, 9, 1, 2]),
        ]);
        let case = (
            proptest::collection::vec(item, 1..=12),
            truncated_tail,
            any::<u32>(),
        );

        let mut runner = TestRunner::new_with_rng(
            Config {
                cases: 256,
                failure_persistence: None,
                ..Config::default()
            },
            TestRng::deterministic_rng(RngAlgorithm::ChaCha),
        );
        runner
            .run(&case, |(items, tail, declared_count)| {
                let bodies: Vec<Vec<u8>> = items.iter().map(GeneratedItem::body).collect();
                let mut batch = envelope_declaring(declared_count, &bodies);
                if let Some(tail) = tail {
                    batch.data.extend_from_slice(&tail);
                }

                let envelope = UnpackedEnvelope::unpack(&batch.data);

                let expected_cost: u32 = items.iter().map(GeneratedItem::expected_cost).sum();
                prop_assert_eq!(envelope.cost(), expected_cost.max(1), "cost of {:?}", items);
                let expected_held: Vec<TopGunMessage> =
                    items.iter().filter_map(GeneratedItem::message).collect();
                prop_assert_eq!(
                    held_messages(&envelope),
                    expected_held.as_slice(),
                    "held messages of {:?}",
                    items
                );
                let units: u32 = held_messages(&envelope).iter().map(dispatched_units).sum();
                prop_assert!(
                    units <= envelope.cost(),
                    "{} operations held for a cost of {}: {:?}",
                    units,
                    envelope.cost(),
                    items
                );
                Ok(())
            })
            .expect("every generated envelope costs what its items cost");
    }

    /// The cost an envelope presents is not below the operations dispatch is
    /// handed from it, with every kind of item that could pull the two apart
    /// in one envelope: an empty batch, an item that does not decode, and a
    /// nested envelope.
    ///
    /// The nested `OP_BATCH` holds 7 operations, a size no other figure of the
    /// test has, so a failing tuple says which list was counted.
    #[tokio::test]
    async fn an_envelope_never_presents_a_cost_below_what_it_dispatches() {
        let first = storable_ops("cost-first", 5);
        let last = storable_ops("cost-last", 4);
        let partitions: BTreeSet<u32> = first
            .iter()
            .chain(&last)
            .map(|op| hash_to_partition(&op.key))
            .collect();
        assert!(
            partitions.len() >= 2,
            "precondition: the nine dispatched keys span at least two partitions, got {partitions:?}"
        );
        let nested = TopGunMessage::Batch(envelope_declaring(
            1,
            &[inner_body(&op_batch_message(storable_ops(
                "cost-nested",
                7,
            )))],
        ));
        let bodies = [
            inner_body(&op_batch_message(first)),
            inner_body(&op_batch_message(Vec::new())),
            vec![0xc1],
            inner_body(&nested),
            inner_body(&op_batch_message(last)),
        ];
        // Charged by framed items, this envelope would cost 5; it dispatches 9.
        // Without that gap the test would not tell the two charges apart.
        assert!(
            9 > bodies.len(),
            "precondition: the operations dispatched exceed the framed item count"
        );
        let batch = envelope_declaring(5, &bodies);
        let fx = build_fold_fixture(Vec::new(), None).await;

        let envelope = UnpackedEnvelope::unpack(&batch.data);
        let cost = envelope.cost();
        dispatched_envelope_frames(&fx, envelope).await;

        let dispatched: usize = fx.received.lock().iter().map(|(_, ops)| *ops).sum();
        assert_eq!(
            (cost, dispatched),
            (12, 9),
            "(cost presented, operations handed to the domain service); (partition, operation count) as received: {:?}",
            fx.received.lock()
        );
    }

    /// An envelope inside an envelope costs one token; its contents are neither
    /// costed nor dispatched, and nothing answers it.
    ///
    /// Both headers declare 7, a count equal to nothing the test expects.
    #[tokio::test]
    async fn a_nested_envelope_costs_one_token_and_is_not_unpacked() {
        let nested = TopGunMessage::Batch(envelope_declaring(
            7,
            &[inner_body(&op_batch_message(storable_ops(
                "nested-only",
                9,
            )))],
        ));
        let outer = envelope_declaring(7, &[inner_body(&nested)]);
        let fx = build_fold_fixture(Vec::new(), None).await;

        let envelope = UnpackedEnvelope::unpack(&outer.data);
        let cost = envelope.cost();
        let frames = dispatched_envelope_frames(&fx, envelope).await;

        // Read once and released: a guard still held by the compared tuple
        // would deadlock the failure message's own read of the list.
        let received = fx.received.lock().clone();
        assert_eq!(
            (cost, received.len(), frames.len()),
            (1, 0, 0),
            "(cost, operations handed to the domain service, frames queued); received: {received:?}, frames: {:?}",
            decode_frames(&frames)
        );
    }

    /// An envelope framing more items than the cap is not decoded at all, costs
    /// its framed item count, and is answered whole with one 413.
    ///
    /// The first item is a storable batch: decoded, it would be held, would
    /// change the cost and would reach the domain service.
    #[tokio::test]
    async fn an_oversized_envelope_is_not_decoded_and_is_refused_whole() {
        let mut bodies = vec![inner_body(&op_batch_message(storable_ops("over-cap", 2)))];
        bodies.resize(MAX_BATCH_INNER_ITEMS + 1, Vec::new());
        let batch = envelope_declaring(1, &bodies);
        let fx = build_fold_fixture(Vec::new(), None).await;

        let envelope = UnpackedEnvelope::unpack(&batch.data);
        let (held, cost) = (held_messages(&envelope).len(), envelope.cost());
        let frames = dispatched_envelope_frames(&fx, envelope).await;

        let received = fx.received.lock().len();
        assert_eq!(
            (held, cost, error_codes(&frames), received),
            (0, 8193, vec!["413".to_string()], 0),
            "(messages held, cost, one label per frame queued, operations handed to the domain service)"
        );
    }

    /// Guests leave no device credential row in a durable store, a user does, and a
    /// credential re-binds only for the kind of principal it was issued to
    /// (`TG-AUTH-002`).
    #[cfg(feature = "rocksdb")]
    #[tokio::test]
    async fn guest_auth_writes_no_device_credential_row() {
        use crate::network::device_identity::CREDENTIAL_MAP;
        use crate::storage::datastores::engine_store::EngineMapDataStore;
        use crate::storage::datastores::rocks_engine::{OpenMode, RocksConfig, RocksKvEngine};
        use crate::storage::map_data_store::MapDataStore;

        let dir = tempfile::tempdir().expect("tempdir");
        let engine = RocksKvEngine::open(
            dir.path(),
            OpenMode::CreateNew,
            &RocksConfig::production(64 * 1024 * 1024, -1),
        )
        .expect("open engine");
        let store: Arc<dyn MapDataStore> =
            Arc::new(EngineMapDataStore::open(Arc::new(engine)).expect("open store"));
        let state = AppState {
            store_factory: Some(Arc::new(RecordStoreFactory::new(
                StorageConfig::default(),
                Arc::clone(&store),
                Vec::new(),
            ))),
            ..AppState::for_test()
        };
        let rows = || async {
            let mut batch = store
                .scan_values(CREDENTIAL_MAP, false, 0)
                .await
                .expect("scan");
            let mut n = batch.records.len();
            while let Some(cursor) = batch.next_cursor.take() {
                batch = store
                    .scan_values_batched(CREDENTIAL_MAP, false, cursor, 0)
                    .await
                    .expect("scan");
                n += batch.records.len();
            }
            n
        };
        let bind = |who: Principal, presented: Option<String>| {
            let state = state.clone();
            async move {
                let (handle, _rx) = state
                    .registry
                    .register(ConnectionKind::Client, &ConnectionConfig::default());
                let (device_id, token) = bind_device_identity(
                    &state,
                    &handle,
                    handle.id,
                    Some(&who),
                    presented.as_deref(),
                )
                .await;
                (device_id.expect("a device is bound"), token)
            }
        };
        let principal = |kind: PrincipalKind| Principal {
            id: "v1".to_string(),
            roles: vec!["USER".to_string()],
            tenant: Some("acme".to_string()),
            kind,
        };
        let guest = principal(PrincipalKind::Guest);
        let user = principal(PrincipalKind::User);

        let mut guest_token = None;
        for _ in 0..100 {
            let (_, token) = bind(guest.clone(), None).await;
            guest_token = Some(token.expect("a guest with no credential is minted one"));
        }
        assert_eq!(rows().await, 0, "100 guest AUTHs leave no credential row");

        let guest_token = guest_token.expect("minted");
        let (guest_device, again) = bind(guest.clone(), Some(guest_token.clone())).await;
        assert_eq!(guest_device, guest_token.split_once('.').expect("shape").0);
        assert!(again.is_none(), "a re-presented guest credential re-binds");

        let (user_device, user_token) = bind(user.clone(), None).await;
        let user_token = user_token.expect("a user with no credential is minted one");
        assert_eq!(rows().await, 1, "one user AUTH leaves one credential row");

        let (device, token) = bind(guest.clone(), Some(user_token)).await;
        assert!(
            token.is_some(),
            "a user credential presented by a guest mints"
        );
        assert_ne!(device, user_device);
        let (device, token) = bind(user, Some(guest_token)).await;
        assert!(
            token.is_some(),
            "a guest credential presented by a user mints"
        );
        assert_ne!(device, guest_device);
        assert_eq!(rows().await, 2, "only the user mints wrote rows");
    }

    /// An `exp` whose sum with the leeway, or whose distance from now, does not
    /// fit leaves the connection without a deadline instead of panicking; an
    /// ordinary one is `exp + leeway` away, and a past one is now (`TG-AUTH-001`).
    #[test]
    fn expiry_deadline_saturates_instead_of_panicking() {
        let now = tokio::time::Instant::now();
        assert_eq!(expiry_deadline(u64::MAX, 60, now), None);
        assert_eq!(expiry_deadline(u64::MAX - 60, 60, now), None);
        assert_eq!(expiry_deadline(u64::MAX, 0, now), None);
        let unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("after the epoch")
            .as_secs();
        let at = expiry_deadline(unix + 100, 60, now).expect("a deadline");
        let away = at.duration_since(now).as_secs();
        assert!((158..=160).contains(&away), "{away} s");
        assert_eq!(expiry_deadline(unix - 600, 60, now), Some(now));
    }

    /// A refresh extends only the connection's own principal — the same tenant,
    /// id, kind and set of roles — and never replaces the stored one; any other
    /// verified principal is 4409, an expired token 4401, any other refusal has
    /// no code (`TG-AUTH-001`).
    #[tokio::test]
    async fn in_band_refresh_extends_only_the_same_principal() {
        let state = AppState::for_test();
        let (handle, _rx) = state
            .registry
            .register(ConnectionKind::Client, &ConnectionConfig::default());
        let stored = Principal {
            id: "v1".to_string(),
            roles: vec!["b".to_string(), "a".to_string()],
            tenant: Some("acme".to_string()),
            kind: PrincipalKind::Guest,
        };
        handle.metadata.write().await.principal = Some(stored.clone());
        let with = |edit: &dyn Fn(&mut Principal)| {
            let mut p = stored.clone();
            edit(&mut p);
            p
        };

        let reordered = with(&|p| p.roles = vec!["a".into(), "b".into(), "a".into()]);
        assert_eq!(
            refresh_principal(&handle, Ok((reordered, 42))).await,
            Ok(42)
        );
        let stored_roles = || async {
            let meta = handle.metadata.read().await;
            meta.principal.as_ref().map(|p| p.roles.clone())
        };
        assert_eq!(
            stored_roles().await,
            Some(stored.roles.clone()),
            "the stored principal keeps its roles in their original order"
        );

        for (case, other) in [
            ("roles", with(&|p| p.roles = vec!["a".into()])),
            ("sub", with(&|p| p.id = "v2".into())),
            ("tenant", with(&|p| p.tenant = Some("other".into()))),
            ("no tenant", with(&|p| p.tenant = None)),
            ("kind", with(&|p| p.kind = PrincipalKind::User)),
        ] {
            let outcome = refresh_principal(&handle, Ok((other, 42))).await;
            assert_eq!(
                outcome.map_err(|(code, _)| code),
                Err(Some(AUTH_FAIL_PRINCIPAL_CHANGED)),
                "{case}"
            );
        }
        let expired = TokenRefusal {
            reason: "ExpiredSignature".into(),
            expired: true,
        };
        assert_eq!(
            refresh_principal(&handle, Err(expired)).await,
            Err((Some(AUTH_FAIL_TOKEN_EXPIRED), "ExpiredSignature".into()))
        );
        // An accepted refresh never waits on a full outbound channel: the read
        // loop that runs it must keep polling the connection's expiry.
        let (full, _full_rx) = state.registry.register(
            ConnectionKind::Client,
            &ConnectionConfig {
                outbound_channel_capacity: 1,
                ..ConnectionConfig::default()
            },
        );
        full.metadata.write().await.principal = Some(stored.clone());
        assert!(
            full.try_send(OutboundMessage::Close(None)),
            "fills the channel"
        );
        let refreshed = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            refresh_principal(&full, Ok((stored.clone(), 7))),
        )
        .await;
        assert_eq!(
            refreshed,
            Ok(Ok(7)),
            "the refresh did not wait on the full channel"
        );

        let invalid = TokenRefusal::from("InvalidSignature".to_string());
        assert_eq!(
            refresh_principal(&handle, Err(invalid)).await,
            Err((None, "InvalidSignature".into()))
        );
        assert_eq!(
            stored_roles().await,
            Some(stored.roles.clone()),
            "no refusal touches the stored principal"
        );
    }

    // -----------------------------------------------------------------------
    // Op-origin floors: dispatched and awaited before a frame's ops
    // (TG-SYNC-005)
    // -----------------------------------------------------------------------

    mod op_origin_floors {
        use super::*;
        use crate::service::domain::crdt::applied_ops::METRIC_OP_REPLAY_FLOORS;
        use topgun_core::messages::base::{OpOrigin, OpOriginFloors};

        const ORIGIN_A: &str = "0123456789abcdef0123456789abcdef";
        const ORIGIN_B: &str = "fedcba9876543210fedcba9876543210";

        fn origin(hex: &str) -> OpOrigin {
            OpOrigin::from_hex(hex).expect("a valid origin")
        }

        fn floors(entries: &[(&str, u64)]) -> OpOriginFloors {
            OpOriginFloors::from_pairs(entries.iter().map(|(hex, floor)| (origin(hex), *floor)))
        }

        /// A put of `key` on `map_name` written by the engine `origin_hex` as
        /// its op `id`.
        fn origin_put(map_name: &str, origin_hex: &str, id: &str, key: &str) -> ClientOp {
            ClientOp {
                op_origin: Some(origin(origin_hex)),
                ..put_op(id, map_name, key, allowed_fields(key))
            }
        }

        fn batch(floors: Option<OpOriginFloors>, ops: Vec<ClientOp>) -> OpBatchMessage {
            OpBatchMessage {
                payload: OpBatchPayload {
                    ops,
                    write_concern: Some(WriteConcern::APPLIED),
                    timeout: Some(5_000),
                    op_origin_floors: floors,
                },
            }
        }

        /// Runs `batch` through the batch handler for a connection
        /// authenticated as `principal` (none on a `NO_AUTH` server) and
        /// returns the frames it queued.
        async fn frames_as(
            fx: &FoldFixture,
            principal: Option<Principal>,
            batch: &OpBatchMessage,
        ) -> Vec<TopGunMessage> {
            let (tx, rx) = mpsc::channel(64);
            dispatch_op_batch(
                batch,
                fx.conn_id,
                principal,
                &fx.classify_svc,
                &fx.dispatcher,
                &tx,
            )
            .await;
            decode_frames(&queued_frames(tx, rx).await)
        }

        async fn frames(fx: &FoldFixture, batch: &OpBatchMessage) -> Vec<TopGunMessage> {
            frames_as(fx, Some(fold_principal()), batch).await
        }

        /// A fixture over no policies whose replay index reports to a
        /// recorder of its own, so its floors gauge can be read.
        async fn recorded_fixture() -> (metrics_exporter_prometheus::PrometheusRecorder, FoldFixture)
        {
            recorded_fixture_with(Vec::new(), false).await
        }

        async fn recorded_fixture_with(
            policies: Vec<PermissionPolicy>,
            tenancy: bool,
        ) -> (metrics_exporter_prometheus::PrometheusRecorder, FoldFixture) {
            let recorder = PrometheusBuilder::new().build_recorder();
            let fx = build_fold_fixture_with(
                policies,
                None,
                None,
                StagedFailure::Overloaded,
                tenancy,
                Some(&recorder),
            )
            .await;
            (recorder, fx)
        }

        /// The floors gauge: how many floors the replay index holds.
        fn floors_held(recorder: &metrics_exporter_prometheus::PrometheusRecorder) -> Option<f64> {
            recorder.handle().render().lines().find_map(|line| {
                let rest = line.strip_prefix(METRIC_OP_REPLAY_FLOORS)?;
                rest.strip_prefix(' ')?.trim().parse().ok()
            })
        }

        /// Partitions of the op-less operations the domain service was handed,
        /// in arrival order: the floors operations.
        fn floors_dispatched(fx: &FoldFixture) -> Vec<Option<u32>> {
            fx.received
                .lock()
                .iter()
                .filter(|(_, op_count)| *op_count == 0)
                .map(|(partition_id, _)| *partition_id)
                .collect()
        }

        /// `h(origin) mod 271`, computed here rather than through the handler's
        /// own function, so the routing rule is checked and not restated.
        fn routed(origin_hex: &str) -> u32 {
            let mut hasher = std::hash::DefaultHasher::new();
            origin(origin_hex).hash(&mut hasher);
            u32::try_from(hasher.finish() % 271).expect("below 271")
        }

        /// The ack ids of `msgs`, in frame order.
        fn acked(msgs: &[TopGunMessage]) -> Vec<String> {
            ack_payloads(msgs)
                .iter()
                .map(|ack| ack.last_id.clone())
                .collect()
        }

        /// A floors frame is dispatched as one op-less operation and answered
        /// with no frame; an op of that origin below the floor sent later is
        /// acknowledged and not applied, while one at the floor is applied.
        #[tokio::test]
        async fn a_floors_frame_is_dispatched_and_answered_with_no_frame() {
            let (recorder, fx) = recorded_fixture().await;
            let sent = frames(&fx, &batch(Some(floors(&[(ORIGIN_A, 10)])), Vec::new())).await;
            assert!(sent.is_empty(), "a floors frame is answered with no frame");
            assert_eq!(floors_dispatched(&fx), vec![Some(routed(ORIGIN_A))]);
            assert_eq!(floors_held(&recorder), Some(1.0), "the floor is installed");

            let below = frames(
                &fx,
                &batch(None, vec![origin_put(FOLD_MAP, ORIGIN_A, "9", "k9")]),
            )
            .await;
            assert_eq!(
                acked(&below),
                vec!["9".to_string()],
                "a skipped op is acked"
            );
            assert!(!fx.holds(FOLD_MAP, "k9").await, "id F - 1 is not applied");

            let at = frames(
                &fx,
                &batch(None, vec![origin_put(FOLD_MAP, ORIGIN_A, "10", "k10")]),
            )
            .await;
            assert_eq!(acked(&at), vec!["10".to_string()]);
            assert!(fx.holds(FOLD_MAP, "k10").await, "id F is applied");
        }

        /// Inside a `BATCH` envelope a floors frame takes the same path
        /// (TG-DISP-001): answered with no frame, and an op below it in a later
        /// item of the same envelope is skipped.
        #[tokio::test]
        async fn a_floors_frame_inside_a_batch_envelope_raises_the_floors() {
            let (recorder, fx) = recorded_fixture().await;
            let sent = enveloped_frames(
                &fx,
                &[
                    TopGunMessage::OpBatch(batch(Some(floors(&[(ORIGIN_A, 10)])), Vec::new())),
                    TopGunMessage::OpBatch(batch(
                        None,
                        vec![origin_put(FOLD_MAP, ORIGIN_A, "5", "k5")],
                    )),
                ],
            )
            .await;
            let sent = decode_frames(&sent);
            assert_eq!(
                acked(&sent),
                vec!["5".to_string()],
                "only the op is answered"
            );
            assert_eq!(sent.len(), 1, "the floors item is answered with no frame");
            assert_eq!(floors_held(&recorder), Some(1.0));
            assert!(
                !fx.holds(FOLD_MAP, "k5").await,
                "the op below the floor is skipped"
            );
        }

        /// One frame with floors and ops: the floors are read from the frame
        /// itself, not from the sub-batches its ops are split into (which
        /// never carry floors), and they are raised before those ops run. An
        /// op of the origin below the floor, never applied, is skipped; the
        /// frame's other ops are applied.
        #[tokio::test]
        async fn a_websocket_frame_carrying_floors_and_ops_raises_the_floors() {
            let (recorder, fx) = recorded_fixture().await;
            let sent = frames(
                &fx,
                &batch(
                    Some(floors(&[(ORIGIN_A, 10)])),
                    vec![
                        origin_put(FOLD_MAP, ORIGIN_A, "5", "below"),
                        origin_put(FOLD_MAP, ORIGIN_B, "6", "other-origin"),
                        put_op("7", FOLD_MAP, "no-origin", allowed_fields("x")),
                    ],
                ),
            )
            .await;
            assert_eq!(acked(&sent), vec!["7".to_string()]);
            assert!(rejections(&sent).is_empty());
            assert_eq!(
                floors_held(&recorder),
                Some(1.0),
                "the frame's floors are raised"
            );
            assert_eq!(floors_dispatched(&fx), vec![Some(routed(ORIGIN_A))]);
            assert!(
                !fx.holds(FOLD_MAP, "below").await,
                "the op below the floor in the same frame is skipped"
            );
            assert!(fx.holds(FOLD_MAP, "other-origin").await);
            assert!(fx.holds(FOLD_MAP, "no-origin").await);
        }

        /// A connection with no principal (a `NO_AUTH` server) has no scope:
        /// its floors are not dispatched and its ops are applied as today.
        #[tokio::test]
        async fn floors_on_a_connection_without_a_principal_are_ignored() {
            let (recorder, fx) = recorded_fixture().await;
            let sent = frames_as(
                &fx,
                None,
                &batch(
                    Some(floors(&[(ORIGIN_A, 10)])),
                    vec![origin_put(FOLD_MAP, ORIGIN_A, "5", "k5")],
                ),
            )
            .await;
            assert_eq!(acked(&sent), vec!["5".to_string()]);
            assert!(floors_dispatched(&fx).is_empty(), "no floors operation");
            assert_eq!(floors_held(&recorder), Some(0.0));
            assert!(fx.holds(FOLD_MAP, "k5").await, "the op is applied");
        }

        /// Puts `raw` in place of the `opOriginFloors` value of `msg` and
        /// decodes the result, so the floors go through the wire decoder.
        fn with_raw_floors(msg: &TopGunMessage, raw: &rmpv::Value) -> TopGunMessage {
            fn replace(value: &mut rmpv::Value, raw: &rmpv::Value) -> bool {
                match value {
                    rmpv::Value::Map(entries) => entries.iter_mut().any(|(key, value)| {
                        if key.as_str() == Some("opOriginFloors") {
                            *value = raw.clone();
                            true
                        } else {
                            replace(value, raw)
                        }
                    }),
                    _ => false,
                }
            }
            let bytes = rmp_serde::to_vec_named(msg).expect("encode");
            let mut value = rmpv::decode::read_value(&mut bytes.as_slice()).expect("read");
            assert!(replace(&mut value, raw), "the frame carries opOriginFloors");
            let mut out = Vec::new();
            rmpv::encode::write_value(&mut out, &value).expect("write");
            rmp_serde::from_slice(&out).expect("the frame decodes")
        }

        /// `{}`, and a map whose every entry the decoder drops.
        fn empty_floors_on_the_wire() -> Vec<rmpv::Value> {
            vec![
                rmpv::Value::Map(Vec::new()),
                rmpv::Value::Map(vec![
                    (rmpv::Value::from("not-an-origin"), rmpv::Value::from(3)),
                    (
                        rmpv::Value::from(ORIGIN_A),
                        rmpv::Value::from("not-a-floor"),
                    ),
                ]),
            ]
        }

        /// Floors that decode empty dispatch nothing: no op-less operation
        /// reaches the service and the floors gauge does not move. Without ops
        /// the frame is answered with no frame; with ops they are applied and
        /// acknowledged as without floors.
        #[tokio::test]
        async fn empty_floors_on_a_websocket_frame_dispatch_nothing() {
            for raw in empty_floors_on_the_wire() {
                let (recorder, fx) = recorded_fixture().await;
                let alone = with_raw_floors(
                    &TopGunMessage::OpBatch(batch(Some(floors(&[(ORIGIN_A, 1)])), Vec::new())),
                    &raw,
                );
                let TopGunMessage::OpBatch(ref alone) = alone else {
                    panic!("an op batch")
                };
                assert_eq!(
                    alone.payload.op_origin_floors,
                    Some(OpOriginFloors::default())
                );
                assert!(frames(&fx, alone).await.is_empty());

                let with_ops = with_raw_floors(
                    &TopGunMessage::OpBatch(batch(
                        Some(floors(&[(ORIGIN_A, 1)])),
                        vec![origin_put(FOLD_MAP, ORIGIN_A, "5", "k5")],
                    )),
                    &raw,
                );
                let TopGunMessage::OpBatch(ref with_ops) = with_ops else {
                    panic!("an op batch")
                };
                assert_eq!(acked(&frames(&fx, with_ops).await), vec!["5".to_string()]);
                assert!(fx.holds(FOLD_MAP, "k5").await);

                assert!(
                    floors_dispatched(&fx).is_empty(),
                    "{raw}: nothing dispatched"
                );
                assert_eq!(floors_held(&recorder), Some(0.0), "{raw}");
            }
        }

        /// Two floors frames of one principal whose first origins differ go to
        /// `h(first origin) mod 271` each, whatever origins follow.
        #[tokio::test]
        async fn floors_frames_are_routed_by_their_first_origin() {
            assert_ne!(
                routed(ORIGIN_A),
                routed(ORIGIN_B),
                "the case needs two partitions"
            );
            let fx = build_fold_fixture(Vec::new(), None).await;
            for entries in [
                [(ORIGIN_A, 3), (ORIGIN_B, 4)],
                [(ORIGIN_B, 4), (ORIGIN_A, 3)],
            ] {
                frames(&fx, &batch(Some(floors(&entries)), Vec::new())).await;
            }
            assert_eq!(
                floors_dispatched(&fx),
                vec![Some(routed(ORIGIN_A)), Some(routed(ORIGIN_B))]
            );
        }

        /// The floors operation passes the real middleware stack with policies
        /// configured and the tenant boundary on: an op-less batch names no
        /// map, so neither refuses it.
        #[tokio::test]
        async fn a_floors_operation_passes_the_middleware_with_policies_and_tenancy_on() {
            const TENANT_MAP: &str = "t1.notes";
            let policies = vec![PermissionPolicy {
                id: "allow-t1-notes".to_string(),
                map_pattern: TENANT_MAP.to_string(),
                key_pattern: None,
                action: PermissionAction::Write,
                effect: PolicyEffect::Allow,
                condition: None,
            }];
            let (recorder, fx) = recorded_fixture_with(policies, true).await;
            let tenant_writer = Principal {
                tenant: Some("t1".to_string()),
                ..fold_principal()
            };
            let sent = frames_as(
                &fx,
                Some(tenant_writer),
                &batch(
                    Some(floors(&[(ORIGIN_A, 10)])),
                    vec![
                        origin_put(TENANT_MAP, ORIGIN_A, "5", "below"),
                        origin_put(TENANT_MAP, ORIGIN_A, "10", "at"),
                    ],
                ),
            )
            .await;
            assert_eq!(acked(&sent), vec!["10".to_string()]);
            assert_eq!(
                floors_dispatched(&fx),
                vec![Some(routed(ORIGIN_A))],
                "the floors operation reached the service"
            );
            assert_eq!(floors_held(&recorder), Some(1.0));
            assert!(!fx.holds(TENANT_MAP, "below").await);
            assert!(fx.holds(TENANT_MAP, "at").await);
        }

        /// A replay of an applied op whose map a policy now denies is refused
        /// by the middleware, ahead of the replay check, and the stored value
        /// stays the first application's.
        #[tokio::test]
        async fn a_replay_of_an_op_a_policy_now_denies_is_refused_and_keeps_the_first_value() {
            let fx = build_fold_fixture(deny_blocked_records(), None).await;
            let write = || batch(None, vec![origin_put(FOLD_MAP, ORIGIN_A, "1", "k1")]);
            assert_eq!(acked(&frames(&fx, &write()).await), vec!["1".to_string()]);
            let first = fx.stored_stamp(FOLD_MAP, "k1").await.expect("applied");

            fx.policy_store
                .upsert_policy(PermissionPolicy {
                    id: "deny-notes".to_string(),
                    map_pattern: FOLD_MAP.to_string(),
                    key_pattern: None,
                    action: PermissionAction::Write,
                    effect: PolicyEffect::Deny,
                    condition: None,
                })
                .await
                .expect("policy upsert");

            let replay = frames(&fx, &write()).await;
            let refused = rejections(&replay);
            assert_eq!(refused.len(), 1, "the replay is refused: {replay:?}");
            assert_eq!(refused[0].0, "1");
            assert!(acked(&replay).is_empty(), "a refused replay is not acked");
            assert_eq!(fx.stored_stamp(FOLD_MAP, "k1").await, Some(first));
            assert_eq!(fx.journalled_keys(), vec!["k1".to_string()]);
        }

        /// In a batch that mixes a replay with a refused op, the ack's
        /// `results` lists the replay as accepted: it was applied before.
        #[tokio::test]
        async fn a_replay_mixed_with_a_refused_op_is_acknowledged_as_accepted() {
            let fx = build_fold_fixture(deny_blocked_records(), None).await;
            let replayed = origin_put(FOLD_MAP, ORIGIN_A, "1", "k1");
            frames(&fx, &batch(None, vec![replayed.clone()])).await;

            let blocked = ClientOp {
                op_origin: Some(origin(ORIGIN_A)),
                ..put_op("2", FOLD_MAP, "k2", blocked_fields())
            };
            let sent = frames(&fx, &batch(None, vec![replayed, blocked])).await;
            assert_eq!(
                rejections(&sent)
                    .iter()
                    .map(|r| r.0.clone())
                    .collect::<Vec<_>>(),
                vec!["2".to_string()]
            );
            let acks = ack_payloads(&sent);
            assert_eq!(acks.len(), 1, "{sent:?}");
            let accepted: Vec<(String, bool)> = acks[0]
                .results
                .as_ref()
                .expect("a partial ack names its ops")
                .iter()
                .map(|result| (result.op_id.clone(), result.success))
                .collect();
            assert_eq!(accepted, vec![("1".to_string(), true)]);
            assert_eq!(fx.journalled_keys(), vec!["k1".to_string()], "applied once");
        }

        #[derive(Clone, Default)]
        struct Capture(Arc<parking_lot::Mutex<Vec<u8>>>);

        impl std::io::Write for Capture {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().extend_from_slice(buf);
                Ok(buf.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        /// No log line of the handler's floors and replay scenarios names an
        /// origin, as hex or as bytes.
        #[tokio::test]
        async fn no_log_of_the_websocket_floors_scenarios_names_the_origin() {
            let capture = Capture::default();
            let writer = capture.clone();
            let subscriber = tracing_subscriber::fmt()
                .with_max_level(tracing::Level::TRACE)
                .with_writer(move || writer.clone())
                .finish();
            // While one dispatcher is registered, a callsite first hit on another
            // test thread takes its interest from that thread's default alone and
            // caches "never", so this capture would miss its events. A second live
            // dispatcher makes every registration ask each of them, this one too.
            let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
            let _guard = tracing::subscriber::set_default(subscriber);

            let fx = build_fold_fixture(deny_blocked_records(), None).await;
            let applied = origin_put(FOLD_MAP, ORIGIN_A, "5", "k5");
            frames(&fx, &batch(None, vec![applied.clone()])).await;
            frames(
                &fx,
                &batch(Some(floors(&[(ORIGIN_A, 10), (ORIGIN_B, 2)])), Vec::new()),
            )
            .await;
            let blocked = ClientOp {
                op_origin: Some(origin(ORIGIN_B)),
                ..put_op("3", FOLD_MAP, "k3", blocked_fields())
            };
            frames(
                &fx,
                &batch(
                    Some(floors(&[(ORIGIN_A, 11)])),
                    vec![
                        applied,
                        blocked,
                        origin_put(FOLD_MAP, ORIGIN_A, "11", "k11"),
                    ],
                ),
            )
            .await;
            frames_as(
                &fx,
                None,
                &batch(Some(floors(&[(ORIGIN_B, 9)])), Vec::new()),
            )
            .await;

            let logged = String::from_utf8_lossy(&capture.0.lock()).to_lowercase();
            assert!(!logged.is_empty(), "the capture saw the scenarios' log");
            for hex in [ORIGIN_A, ORIGIN_B] {
                let bytes: Vec<u8> = (0..hex.len())
                    .step_by(2)
                    .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
                    .collect();
                assert!(!logged.contains(hex), "an origin's hex is logged");
                assert!(
                    !logged.contains(&format!("{bytes:?}")),
                    "an origin's bytes are logged"
                );
            }
        }
    }
}

/// The client writer at every size boundary (`TG-WS-001`): the frames it
/// builds, the bytes it puts on the wire, and how it behaves under control
/// frames and a slow reader.
#[cfg(test)]
mod writer_tests {
    use std::sync::Arc;
    use std::time::Duration;

    use futures_util::stream::{SplitSink, SplitStream};
    use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
    use tokio::sync::{oneshot, Notify};
    use tokio::task::JoinHandle;

    use super::*;

    /// The fragment length at the default connection settings.
    const F: usize = 393_206;
    /// Every socket buffer in these tests: far below `F`, so the writer meets
    /// back-pressure inside a message.
    const DUPLEX: usize = 64 * 1024;
    const BOUNDARY_LENGTHS: [usize; 15] = [
        0,
        1,
        F - 1,
        F,
        F + 1,
        2 * F,
        2 * F + 1,
        523_264,
        524_278,
        524_279,
        524_288,
        524_289,
        2_097_152,
        2_097_153,
        4_400_000,
    ];

    const OP_CONTINUE: u8 = 0x0;
    const OP_BINARY: u8 = 0x2;
    const OP_CLOSE: u8 = 0x8;
    const OP_PONG: u8 = 0xA;

    /// An empty delta stage over `tx`'s channel, for a writer driven without a
    /// connection.
    fn writer_stage(tx: &mpsc::Sender<OutboundMessage>) -> Arc<DeltaStage> {
        Arc::new(DeltaStage::new(
            ConnectionId(0),
            tx.downgrade(),
            Arc::default(),
            mpsc::unbounded_channel().0,
        ))
    }

    /// A payload whose every byte depends on its message and its position, so
    /// a lost, doubled or reordered byte is seen.
    fn payload(message: usize, len: usize) -> Vec<u8> {
        (0..len)
            .map(|at| u8::try_from((at * 31 + message * 7) % 251).expect("below 251"))
            .collect()
    }

    /// `(opcode, fin, payload length)` of each frame.
    fn shapes(frames: &[Frame]) -> Vec<(OpCode, bool, usize)> {
        frames
            .iter()
            .map(|f| (f.header().opcode, f.header().is_final, f.payload().len()))
            .collect()
    }

    /// The frame shapes a message of `len` bytes must have: one `Binary` frame
    /// with `fin` up to `F`, else `Binary` without `fin`, `Continue` frames,
    /// and a last `Continue` with `fin`, each of at most `F` bytes.
    fn expected_shapes(len: usize) -> Vec<(u8, bool, usize)> {
        if len <= F {
            return vec![(OP_BINARY, true, len)];
        }
        let count = len.div_ceil(F);
        (0..count)
            .map(|at| {
                let opcode = if at == 0 { OP_BINARY } else { OP_CONTINUE };
                let fin = at + 1 == count;
                let size = if fin { len - at * F } else { F };
                (opcode, fin, size)
            })
            .collect()
    }

    fn opcode_byte(opcode: OpCode) -> u8 {
        u8::from(opcode)
    }

    #[test]
    fn frame_builder_shapes_at_every_boundary() {
        for (message, len) in BOUNDARY_LENGTHS.into_iter().enumerate() {
            let bytes = payload(message, len);
            let frames: Vec<Frame> = message_frames(Bytes::from(bytes.clone()), F).collect();
            let got: Vec<(u8, bool, usize)> = shapes(&frames)
                .into_iter()
                .map(|(opcode, fin, size)| (opcode_byte(opcode), fin, size))
                .collect();
            assert_eq!(got, expected_shapes(len), "frame shapes for {len} bytes");
            for frame in &frames {
                assert!(frame.payload().len() <= F, "{len}: a frame above F");
                assert!(
                    len == 0 || !frame.payload().is_empty(),
                    "{len}: empty frame"
                );
            }
            let joined: Vec<u8> = frames
                .iter()
                .flat_map(|f| f.payload().iter().copied())
                .collect();
            assert!(joined == bytes, "{len}: payloads do not rejoin the message");
        }
    }

    #[test]
    fn ws_config_carries_every_connection_limit() {
        let custom = ConnectionConfig {
            ws_write_buffer_size: 64 * 1024,
            ws_max_write_buffer_size: 1 << 20,
            ws_max_message_size: 3 << 20,
            ws_max_frame_size: (1 << 20) + 1,
            ..ConnectionConfig::default()
        };
        for connection in [ConnectionConfig::default(), custom] {
            let config = ws_config(&connection);
            assert_eq!(config.write_buffer_size, connection.ws_write_buffer_size);
            assert_eq!(
                config.max_write_buffer_size,
                connection.ws_max_write_buffer_size
            );
            assert_eq!(
                config.max_message_size,
                Some(connection.ws_max_message_size)
            );
            assert_eq!(config.max_frame_size, Some(connection.ws_max_frame_size));
            assert_eq!(config.read_buffer_size, 128 * 1024);
            assert!(!config.accept_unmasked_frames);
        }
    }

    /// One frame as the tap saw it on the server-to-client byte stream.
    #[derive(Debug, Clone)]
    struct WireFrame {
        opcode: u8,
        fin: bool,
        len: usize,
        /// Kept for control frames only (at most 125 bytes).
        control: Vec<u8>,
    }

    /// Parses the frame at the front of `buf` if it is complete: a server
    /// frame, so never masked, with a 7-, 16- or 64-bit length.
    fn parse_frame(buf: &[u8]) -> Option<(WireFrame, usize)> {
        if buf.len() < 2 {
            return None;
        }
        assert_eq!(buf[1] & 0x80, 0, "a server frame is never masked");
        let (len, header) = match buf[1] & 0x7F {
            126 => {
                let ext = buf.get(2..4)?;
                (usize::from(u16::from_be_bytes([ext[0], ext[1]])), 4)
            }
            127 => {
                let ext: [u8; 8] = buf.get(2..10)?.try_into().expect("eight bytes");
                (
                    usize::try_from(u64::from_be_bytes(ext)).expect("fits usize"),
                    10,
                )
            }
            short => (usize::from(short), 2),
        };
        let body = buf.get(header..header + len)?;
        let opcode = buf[0] & 0x0F;
        let frame = WireFrame {
            opcode,
            fin: buf[0] & 0x80 != 0,
            len,
            control: if opcode >= 0x8 {
                body.to_vec()
            } else {
                Vec::new()
            },
        };
        Some((frame, header + len))
    }

    /// A relay between the server's socket and the client's that records
    /// every server frame. With `hold`, it stops reading the server's side
    /// once it has passed on the first fragment of a fragmented message, and
    /// reads on when `release` is notified.
    struct Tap {
        frames: Arc<parking_lot::Mutex<Vec<WireFrame>>>,
        held: oneshot::Receiver<()>,
        release: Arc<Notify>,
    }

    fn tap(server: DuplexStream, client: DuplexStream, hold: bool) -> Tap {
        let (mut server_read, mut server_write) = tokio::io::split(server);
        let (mut client_read, mut client_write) = tokio::io::split(client);
        tokio::spawn(async move {
            let _ = tokio::io::copy(&mut client_read, &mut server_write).await;
            let _ = server_write.shutdown().await;
        });
        let frames = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let release = Arc::new(Notify::new());
        let (signal_held, on_held) = oneshot::channel();
        let (recorded, released) = (Arc::clone(&frames), Arc::clone(&release));
        tokio::spawn(async move {
            let mut held_tx = hold.then_some(signal_held);
            let mut client_gone = false;
            let mut buf = Vec::new();
            let mut chunk = vec![0u8; 16 * 1024];
            loop {
                while let Some((frame, size)) = parse_frame(&buf) {
                    // Record before forwarding, so the record never depends on
                    // when the client reads.
                    let first_fragment = frame.opcode == OP_BINARY && !frame.fin;
                    recorded.lock().push(frame);
                    // A client that has stopped reading must not stop the
                    // record of what the server sends.
                    if !client_gone && client_write.write_all(&buf[..size]).await.is_err() {
                        client_gone = true;
                    }
                    buf.drain(..size);
                    if first_fragment {
                        if let Some(tx) = held_tx.take() {
                            let _ = tx.send(());
                            released.notified().await;
                        }
                    }
                }
                match server_read.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                }
            }
            let _ = client_write.shutdown().await;
        });
        Tap {
            frames,
            held: on_held,
            release,
        }
    }

    type ClientSocket = WebSocketStream<DuplexStream>;

    /// The real writer on a server socket, a reader that drains the server
    /// side as `handle_socket` does, and a client behind a tap.
    struct Harness {
        tx: mpsc::Sender<OutboundMessage>,
        writer: JoinHandle<()>,
        client_sink: SplitSink<ClientSocket, Message>,
        client_stream: SplitStream<ClientSocket>,
        tap: Tap,
    }

    async fn harness(hold: bool) -> Harness {
        harness_with(hold, false).await
    }

    /// The harness on a connection that opted in to chunked delivery when
    /// `chunked`, with the default settings.
    async fn harness_with(hold: bool, chunked: bool) -> Harness {
        harness_queued(hold, chunked, Vec::new()).await
    }

    /// The harness with `queued` already in the writer's queue when the writer
    /// starts, so the writer's first decisions see all of them.
    async fn harness_queued(hold: bool, chunked: bool, queued: Vec<OutboundMessage>) -> Harness {
        let connection = ConnectionConfig::default();
        let (server_io, tap_server) = tokio::io::duplex(DUPLEX);
        let (tap_client, client_io) = tokio::io::duplex(DUPLEX);
        let tap = tap(tap_server, tap_client, hold);
        let server =
            WebSocketStream::from_raw_socket(server_io, Role::Server, Some(ws_config(&connection)))
                .await;
        // A frame above F would fail the client's read, and a message of the
        // largest tested size must fit.
        let client_config = WebSocketConfig::default()
            .max_frame_size(Some(F))
            .max_message_size(Some(8 << 20));
        let client =
            WebSocketStream::from_raw_socket(client_io, Role::Client, Some(client_config)).await;
        let (sink, mut stream) = server.split();
        tokio::spawn(async move {
            while let Some(Ok(message)) = stream.next().await {
                if matches!(message, Message::Close(_)) {
                    break;
                }
            }
        });
        let (tx, rx) = mpsc::channel(256);
        for msg in queued {
            tx.try_send(msg).expect("the queue holds every input");
        }
        let framing = OutboundFraming::new(&connection, chunked);
        let writer = tokio::spawn(outbound_task(
            sink,
            rx,
            framing,
            writer_stage(&tx),
            CancellationToken::new(),
        ));
        let (client_sink, client_stream) = client.split();
        Harness {
            tx,
            writer,
            client_sink,
            client_stream,
            tap,
        }
    }

    /// Reads `count` binary messages, failing on a Close, a read error, or
    /// silence for `within`.
    async fn read_messages(
        stream: &mut SplitStream<ClientSocket>,
        count: usize,
        within: Duration,
    ) -> Vec<Bytes> {
        let mut got = Vec::with_capacity(count);
        while got.len() < count {
            let next = tokio::time::timeout(within, stream.next())
                .await
                .unwrap_or_else(|_| panic!("no message within {within:?} after {}", got.len()))
                .expect("the connection stays open");
            match next.expect("no read error (a frame above F is one)") {
                Message::Binary(bytes) => got.push(bytes),
                Message::Close(frame) => panic!("closed after {} messages: {frame:?}", got.len()),
                _ => {}
            }
        }
        got
    }

    /// Groups the data frames the tap saw into messages, as `(opcode, fin,
    /// len)` per frame.
    fn wire_messages(frames: &[WireFrame]) -> Vec<Vec<(u8, bool, usize)>> {
        let mut messages: Vec<Vec<(u8, bool, usize)>> = Vec::new();
        let mut open = false;
        for frame in frames.iter().filter(|f| f.opcode < 0x8) {
            if !open {
                messages.push(Vec::new());
            }
            messages.last_mut().expect("a message is open").push((
                frame.opcode,
                frame.fin,
                frame.len,
            ));
            open = !frame.fin;
        }
        messages
    }

    #[tokio::test]
    async fn writer_delivers_every_size_whole_in_order() {
        let mut h = harness(false).await;
        let mut lengths = Vec::new();
        for len in BOUNDARY_LENGTHS.into_iter().filter(|&len| len > 0) {
            lengths.push(len);
            lengths.push(16);
        }
        let expected: Vec<Vec<u8>> = lengths
            .iter()
            .enumerate()
            .map(|(message, &len)| payload(message, len))
            .collect();
        let sender = h.tx.clone();
        let to_send = expected.clone();
        tokio::spawn(async move {
            for bytes in to_send {
                sender
                    .send(OutboundMessage::Binary(bytes))
                    .await
                    .expect("queue open");
            }
        });

        let got = read_messages(&mut h.client_stream, lengths.len(), Duration::from_secs(30)).await;
        for (at, (got, want)) in got.iter().zip(&expected).enumerate() {
            assert!(
                got[..] == want[..],
                "message {at} ({} bytes) differs",
                want.len()
            );
        }

        let frames = h.tap.frames.lock().clone();
        let on_wire = wire_messages(&frames);
        let want_wire: Vec<Vec<(u8, bool, usize)>> =
            lengths.iter().map(|&len| expected_shapes(len)).collect();
        assert_eq!(on_wire, want_wire, "frame shapes on the wire");
        assert!(frames.iter().all(|f| f.len <= F), "a frame above F");
        assert!(
            frames.iter().all(|f| f.opcode != OP_CLOSE),
            "the server closed the connection"
        );
        assert!(!h.writer.is_finished(), "the writer ended");
    }

    #[tokio::test]
    async fn whole_message_writer_frames_a_shared_message_as_binary() {
        let mut h = harness(false).await;
        let lengths = [16, F + 1];
        let expected: Vec<Vec<u8>> = lengths
            .iter()
            .enumerate()
            .map(|(message, &len)| payload(message, len))
            .collect();
        for bytes in &expected {
            h.tx.send(OutboundMessage::Shared(Bytes::from(bytes.clone())))
                .await
                .expect("queue open");
        }

        let got = read_messages(&mut h.client_stream, lengths.len(), Duration::from_secs(30)).await;
        for (at, (got, want)) in got.iter().zip(&expected).enumerate() {
            assert!(got[..] == want[..], "message {at} differs");
        }
        let frames = h.tap.frames.lock().clone();
        let want_wire: Vec<Vec<(u8, bool, usize)>> =
            lengths.iter().map(|&len| expected_shapes(len)).collect();
        assert_eq!(
            wire_messages(&frames),
            want_wire,
            "frame shapes on the wire"
        );
        assert!(!h.writer.is_finished(), "the writer ended");
    }

    #[tokio::test]
    async fn writer_answers_ping_between_fragments() {
        let mut h = harness(true).await;
        let message = payload(1, 4_400_000);
        h.tx.send(OutboundMessage::Binary(message.clone()))
            .await
            .expect("queue open");
        let mut client_stream = h.client_stream;
        let reader = tokio::spawn(async move {
            read_messages(&mut client_stream, 1, Duration::from_secs(10)).await
        });
        tokio::time::timeout(Duration::from_secs(10), &mut h.tap.held)
            .await
            .expect("the first fragment within 10 s")
            .expect("tap alive");
        h.client_sink
            .send(Message::Ping(Bytes::from_static(b"mid-message")))
            .await
            .expect("ping sent");
        tokio::time::sleep(Duration::from_millis(100)).await;
        h.tap.release.notify_one();

        let got = reader.await.expect("the client reader does not panic");
        assert!(got[0][..] == message[..], "the message arrived changed");
        let frames = h.tap.frames.lock().clone();
        let pong = frames
            .iter()
            .position(|f| f.opcode == OP_PONG && f.control == b"mid-message")
            .expect("a Pong with the Ping's payload");
        let last = frames
            .iter()
            .position(|f| f.opcode == OP_CONTINUE && f.fin)
            .expect("the message's last frame");
        assert!(
            pong < last,
            "the Pong came after the last frame ({pong} vs {last})"
        );
        assert_eq!(
            frames.iter().filter(|f| f.opcode < 0x8).count(),
            4_400_000_usize.div_ceil(F)
        );
    }

    #[tokio::test]
    async fn writer_stops_cleanly_on_close_between_fragments() {
        let mut h = harness(true).await;
        h.tx.send(OutboundMessage::Binary(payload(1, 4_400_000)))
            .await
            .expect("queue open");
        // Keep the client reading so the tap can pass on what the server sends.
        let mut client_stream = h.client_stream;
        tokio::spawn(async move { while let Some(Ok(_)) = client_stream.next().await {} });
        tokio::time::timeout(Duration::from_secs(10), &mut h.tap.held)
            .await
            .expect("the first fragment within 10 s")
            .expect("tap alive");
        h.client_sink
            .send(Message::Close(None))
            .await
            .expect("close sent");
        tokio::time::sleep(Duration::from_millis(100)).await;
        h.tap.release.notify_one();

        tokio::time::timeout(Duration::from_secs(2), h.writer)
            .await
            .expect("the writer ends within 2 s")
            .expect("the writer does not panic");
        let frames = h.tap.frames.lock().clone();
        let close = frames
            .iter()
            .position(|f| f.opcode == OP_CLOSE)
            .expect("the server answers the Close");
        assert!(
            frames[close..].iter().all(|f| f.opcode >= 0x8),
            "a data frame after the server's Close"
        );
    }

    #[tokio::test]
    async fn writer_pends_on_slow_reader_without_closing() {
        let mut h = harness(false).await;
        let messages = [payload(0, 4_400_000), payload(1, 16), payload(2, 16)];
        for bytes in &messages {
            h.tx.send(OutboundMessage::Binary(bytes.clone()))
                .await
                .expect("queue open");
        }
        // The client reads nothing for 500 ms: the writer must wait on the
        // full socket, not give up on it.
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!h.writer.is_finished(), "the writer ended on a slow reader");

        let got = read_messages(&mut h.client_stream, 3, Duration::from_secs(10)).await;
        for (got, want) in got.iter().zip(&messages) {
            assert!(got[..] == want[..], "a message arrived changed");
        }
        assert!(
            h.tap.frames.lock().iter().all(|f| f.opcode != OP_CLOSE),
            "the server closed the connection"
        );
    }

    /// The default effective chunk length.
    const C: usize = 65_536;

    /// Decodes one whole `CHUNK` message, checking its encoding: a map of
    /// exactly `type`, `last` and `data`, in that order, and nothing after it.
    fn decode_chunk(message: &[u8]) -> (bool, Vec<u8>) {
        let mut cursor = std::io::Cursor::new(message);
        let value = rmpv::decode::read_value(&mut cursor).expect("a CHUNK decodes");
        assert_eq!(
            usize::try_from(cursor.position()).expect("fits usize"),
            message.len(),
            "bytes after the CHUNK map"
        );
        let rmpv::Value::Map(entries) = value else {
            panic!("a CHUNK is a map: {value:?}");
        };
        let keys: Vec<&str> = entries
            .iter()
            .map(|(key, _)| key.as_str().expect("a string key"))
            .collect();
        assert_eq!(keys, ["type", "last", "data"], "CHUNK keys and their order");
        assert_eq!(entries[0].1.as_str(), Some("CHUNK"));
        let last = entries[1].1.as_bool().expect("last is a bool");
        let rmpv::Value::Binary(data) = &entries[2].1 else {
            panic!("data is bin: {:?}", entries[2].1);
        };
        (last, data.clone())
    }

    /// Checks the frames `outbound_frames` gives for `input` under a framing
    /// whose chunk length is `chunk_len`, and returns how many `CHUNK`s there
    /// are (0 for the whole-message frames).
    fn check_chunk_frames(input: &Bytes, framing: OutboundFraming) -> usize {
        let chunk_len = framing.chunk_len.expect("a chunked framing");
        let frames: Vec<(Frame, bool)> = outbound_frames(input.clone(), framing).collect();
        let len = input.len();
        if len <= chunk_len {
            let got: Vec<(u8, bool, usize, bool)> = frames
                .iter()
                .map(|(f, flush)| {
                    (
                        opcode_byte(f.header().opcode),
                        f.header().is_final,
                        f.payload().len(),
                        *flush,
                    )
                })
                .collect();
            assert_eq!(got, [(OP_BINARY, true, len, true)], "{len}: whole frame");
            assert!(frames[0].0.payload()[..] == input[..], "{len}: payload");
            return 0;
        }
        assert_eq!(frames.len() % 2, 0, "{len}: every CHUNK is two frames");
        let count = frames.len() / 2;
        assert_eq!(count, len.div_ceil(chunk_len), "{len}: CHUNK count");
        let base = input.as_ptr() as usize;
        let mut joined = Vec::with_capacity(len);
        for (at, pair) in frames.chunks(2).enumerate() {
            let ((header, header_flush), (data, data_flush)) = (&pair[0], &pair[1]);
            assert_eq!(opcode_byte(header.header().opcode), OP_BINARY);
            assert!(!header.header().is_final, "{len}: header frame with fin");
            assert!(!header_flush, "{len}: the header frame flushes alone");
            assert!(header.payload().len() <= CHUNK_HEADER_MAX, "{len}: header");
            assert!(header.payload().len() <= framing.fragment_len);
            assert_eq!(opcode_byte(data.header().opcode), OP_CONTINUE);
            assert!(data.header().is_final, "{len}: data frame without fin");
            assert!(data_flush, "{len}: the data frame does not flush");
            assert!(!data.payload().is_empty(), "{len}: empty CHUNK {at}");
            assert!(data.payload().len() <= chunk_len, "{len}: CHUNK above C");
            assert!(data.payload().len() <= framing.fragment_len);
            let at_ptr = data.payload().as_ptr() as usize;
            assert!(
                at_ptr >= base && at_ptr + data.payload().len() <= base + len,
                "{len}: CHUNK {at} is a copy, not a view of the message"
            );
            let mut message = header.payload().to_vec();
            message.extend_from_slice(data.payload());
            let (last, bytes) = decode_chunk(&message);
            assert_eq!(last, at + 1 == count, "{len}: last on CHUNK {at}");
            joined.extend_from_slice(&bytes);
        }
        assert!(joined[..] == input[..], "{len}: CHUNKs do not rejoin");
        count
    }

    #[test]
    fn chunk_capability_needs_the_exact_pair() {
        let cases = [
            (None, false),
            (Some(""), false),
            (Some("tg_chunks=1"), true),
            (Some("a=b&tg_chunks=1"), true),
            (Some("tg_chunks=1&a=b"), true),
            (Some("tg_chunks=0"), false),
            (Some("tg_chunks=1x"), false),
            (Some("tg_chunks"), false),
            (Some("TG_CHUNKS=1"), false),
            (Some("xtg_chunks=1"), false),
        ];
        for (query, want) in cases {
            assert_eq!(chunk_capability(query), want, "{query:?}");
        }
    }

    #[test]
    fn chunk_builder_shapes_at_every_boundary() {
        for chunk_len in [C, 16] {
            let framing = OutboundFraming {
                fragment_len: F,
                chunk_len: Some(chunk_len),
            };
            let lengths = [
                0,
                1,
                chunk_len - 1,
                chunk_len,
                chunk_len + 1,
                2 * chunk_len - 1,
                2 * chunk_len,
                2 * chunk_len + 1,
                4_400_000,
            ];
            for (message, len) in lengths.into_iter().enumerate() {
                let input = Bytes::from(payload(message, len));
                let count = check_chunk_frames(&input, framing);
                let want = if len <= chunk_len {
                    0
                } else {
                    len.div_ceil(chunk_len)
                };
                assert_eq!(count, want, "C = {chunk_len}, {len} bytes");
            }
        }
    }

    #[test]
    fn outbound_framing_clamps_the_chunk_length() {
        let default = ConnectionConfig::default();
        let f = default.outbound_fragment_len();
        assert_eq!(
            OutboundFraming::new(&default, false),
            OutboundFraming {
                fragment_len: f,
                chunk_len: None
            }
        );
        assert_eq!(OutboundFraming::new(&default, true).chunk_len, Some(C));

        let zero = ConnectionConfig {
            outbound_chunk_len: 0,
            ..ConnectionConfig::default()
        };
        let framing = OutboundFraming::new(&zero, true);
        assert_eq!(framing.chunk_len, Some(1), "a chunk length of 0");
        assert_eq!(check_chunk_frames(&Bytes::from_static(b"abc"), framing), 3);

        for configured in [f, usize::MAX] {
            let oversized = ConnectionConfig {
                outbound_chunk_len: configured,
                ..ConnectionConfig::default()
            };
            let framing = OutboundFraming::new(&oversized, true);
            assert_eq!(
                framing.chunk_len,
                Some(f - CHUNK_HEADER_MAX),
                "{configured}"
            );
            let input = Bytes::from(payload(3, 4_400_000));
            assert_eq!(
                check_chunk_frames(&input, framing),
                4_400_000_usize.div_ceil(f - CHUNK_HEADER_MAX)
            );
        }

        let tight = |budget: usize| ConnectionConfig {
            ws_write_buffer_size: 1_000,
            ws_max_write_buffer_size: 1_010 + budget,
            ..ConnectionConfig::default()
        };
        let thirty_two = tight(32);
        assert_eq!(thirty_two.outbound_fragment_len(), 32);
        let framing = OutboundFraming::new(&thirty_two, true);
        assert_eq!(framing.chunk_len, None, "no CHUNK fits a 32-byte frame");
        let frames: Vec<(Frame, bool)> =
            outbound_frames(Bytes::from(payload(4, 4_400_000)), framing).collect();
        assert_eq!(frames.len(), 4_400_000_usize.div_ceil(32));
        assert!(frames
            .iter()
            .all(|(f, flush)| *flush && f.payload().len() == 32));
        assert_eq!(opcode_byte(frames[0].0.header().opcode), OP_BINARY);
        assert!(frames[1..]
            .iter()
            .all(|(f, _)| opcode_byte(f.header().opcode) == OP_CONTINUE));

        let thirty_three = tight(33);
        assert_eq!(thirty_three.outbound_fragment_len(), 33);
        assert_eq!(OutboundFraming::new(&thirty_three, true).chunk_len, Some(1));
    }

    /// Reads messages until the server's Close, failing on a read error or
    /// silence for `within`.
    async fn read_until_close(
        stream: &mut SplitStream<ClientSocket>,
        within: Duration,
    ) -> Vec<Bytes> {
        let mut got = Vec::new();
        loop {
            let next = tokio::time::timeout(within, stream.next())
                .await
                .unwrap_or_else(|_| panic!("no message within {within:?} after {}", got.len()));
            match next {
                Some(Ok(Message::Binary(bytes))) => got.push(bytes),
                Some(Ok(Message::Close(_))) | None => return got,
                Some(Ok(_)) => {}
                Some(Err(e)) => panic!("read error after {} messages: {e}", got.len()),
            }
        }
    }

    /// The `CHUNK`s of `messages`, which must rejoin `want`.
    fn rejoin_chunks(messages: &[Bytes], want: &[u8]) {
        let mut joined = Vec::with_capacity(want.len());
        for (at, message) in messages.iter().enumerate() {
            let (last, data) = decode_chunk(message);
            assert_eq!(last, at + 1 == messages.len(), "last on CHUNK {at}");
            assert!(!data.is_empty(), "empty CHUNK {at}");
            joined.extend_from_slice(&data);
        }
        assert!(
            joined[..] == want[..],
            "the CHUNKs do not rejoin the message"
        );
    }

    #[tokio::test]
    async fn chunked_writer_sends_every_chunk_before_the_next_message() {
        let mut h = harness_with(false, true).await;
        let big = payload(1, 4_400_000);
        let small = payload(2, 10);
        for bytes in [&big, &small] {
            h.tx.send(OutboundMessage::Binary(bytes.clone()))
                .await
                .expect("queue open");
        }
        let k = 4_400_000_usize.div_ceil(C);
        let got = read_messages(&mut h.client_stream, k + 1, Duration::from_secs(30)).await;
        rejoin_chunks(&got[..k], &big);
        assert!(got[k][..] == small[..], "the small message arrived changed");

        let frames = h.tap.frames.lock().clone();
        let on_wire = wire_messages(&frames);
        assert_eq!(on_wire.len(), k + 1, "WebSocket messages on the wire");
        for (at, message) in on_wire[..k].iter().enumerate() {
            let data = if at + 1 == k { 4_400_000 - at * C } else { C };
            assert_eq!(message.len(), 2, "CHUNK {at} is two frames");
            assert_eq!((message[0].0, message[0].1), (OP_BINARY, false));
            assert!(message[0].2 <= CHUNK_HEADER_MAX);
            assert_eq!(message[1], (OP_CONTINUE, true, data), "CHUNK {at}");
        }
        assert_eq!(on_wire[k], expected_shapes(10));
        assert!(frames.iter().all(|f| f.opcode != OP_CLOSE), "closed");
        assert!(!h.writer.is_finished(), "the writer ended");
    }

    #[tokio::test]
    async fn chunked_writer_sends_a_queued_close_after_the_last_chunk() {
        let mut h = harness_with(false, true).await;
        let big = payload(1, 4_400_000);
        h.tx.send(OutboundMessage::Binary(big.clone()))
            .await
            .expect("queue open");
        h.tx.send(OutboundMessage::Close(None))
            .await
            .expect("queue open");
        let got = read_until_close(&mut h.client_stream, Duration::from_secs(30)).await;
        assert_eq!(
            got.len(),
            4_400_000_usize.div_ceil(C),
            "CHUNKs before the Close"
        );
        rejoin_chunks(&got, &big);
        let frames = h.tap.frames.lock().clone();
        let close = frames
            .iter()
            .position(|f| f.opcode == OP_CLOSE)
            .expect("the server's Close");
        assert!(
            frames[close..].iter().all(|f| f.opcode >= 0x8),
            "a data frame after the Close"
        );
    }

    #[tokio::test]
    async fn chunked_writer_answers_ping_between_chunks() {
        let mut h = harness_with(true, true).await;
        let big = payload(1, 4_400_000);
        h.tx.send(OutboundMessage::Binary(big.clone()))
            .await
            .expect("queue open");
        let k = 4_400_000_usize.div_ceil(C);
        let mut client_stream = h.client_stream;
        let reader = tokio::spawn(async move {
            read_messages(&mut client_stream, k, Duration::from_secs(10)).await
        });
        tokio::time::timeout(Duration::from_secs(10), &mut h.tap.held)
            .await
            .expect("the first CHUNK within 10 s")
            .expect("tap alive");
        h.client_sink
            .send(Message::Ping(Bytes::from_static(b"mid-chunks")))
            .await
            .expect("ping sent");
        tokio::time::sleep(Duration::from_millis(100)).await;
        h.tap.release.notify_one();

        let got = reader.await.expect("the client reader does not panic");
        rejoin_chunks(&got, &big);
        let frames = h.tap.frames.lock().clone();
        let pong = frames
            .iter()
            .position(|f| f.opcode == OP_PONG && f.control == b"mid-chunks")
            .expect("a Pong with the Ping's payload");
        let last = frames
            .iter()
            .rposition(|f| f.opcode == OP_CONTINUE && f.fin)
            .expect("the last CHUNK's data frame");
        assert!(
            pong < last,
            "the Pong came after the last CHUNK ({pong} vs {last})"
        );
    }

    #[tokio::test]
    async fn whole_message_writer_keeps_the_legacy_frames() {
        let mut h = harness(false).await;
        let big = payload(1, 4_400_000);
        let small = payload(2, 10);
        for bytes in [&big, &small] {
            h.tx.send(OutboundMessage::Binary(bytes.clone()))
                .await
                .expect("queue open");
        }
        h.tx.send(OutboundMessage::Close(None))
            .await
            .expect("queue open");
        let got = read_until_close(&mut h.client_stream, Duration::from_secs(30)).await;
        assert_eq!(got.len(), 2, "whole messages, no CHUNK");
        assert!(got[0][..] == big[..] && got[1][..] == small[..]);
        let frames = h.tap.frames.lock().clone();
        assert_eq!(
            wire_messages(&frames),
            vec![expected_shapes(4_400_000), expected_shapes(10)]
        );
    }

    // ---- Passing small messages between the CHUNKs of an answer (TG-WS-004) ----

    use std::collections::HashMap as Lookup;
    use std::pin::Pin;
    use std::task::{Context as TaskContext, Poll};
    use topgun_core::messages::base::ChangeEventType;
    use topgun_core::messages::client_events::{QueryUpdatePayload, ServerEventPayload};
    use topgun_core::messages::hybrid::{HybridSearchRespPayload, HybridSearchUpdatePayload};
    use topgun_core::messages::messaging::PongData;
    use topgun_core::messages::query::{QueryRespMessage, QueryRespPayload, QueryResultEntry};
    use topgun_core::messages::search::{SearchRespPayload, SearchUpdatePayload};

    fn encode(message: &TopGunMessage) -> Vec<u8> {
        rmp_serde::to_vec_named(message).expect("encodes")
    }

    fn query_resp(id: &str, value: String) -> TopGunMessage {
        TopGunMessage::QueryResp(QueryRespMessage {
            payload: QueryRespPayload {
                query_id: id.to_string(),
                results: vec![QueryResultEntry {
                    key: "k".to_string(),
                    value: rmpv::Value::String(value.into()),
                }],
                ..Default::default()
            },
        })
    }

    fn query_update(id: &str, value: String) -> TopGunMessage {
        TopGunMessage::QueryUpdate {
            payload: QueryUpdatePayload {
                query_id: id.to_string(),
                key: "k".to_string(),
                value: rmpv::Value::String(value.into()),
                change_type: ChangeEventType::UPDATE,
                stamp: None,
            },
        }
    }

    fn server_event(key: String) -> TopGunMessage {
        TopGunMessage::ServerEvent {
            payload: ServerEventPayload {
                map_name: "m".to_string(),
                key,
                ..Default::default()
            },
        }
    }

    /// The encoding of `build(pad)` with `pad` chosen so the encoding is a
    /// few bytes short of `len`, never longer: a `3C` input then has exactly
    /// three `CHUNK`s.
    fn padded(len: usize, build: impl Fn(String) -> TopGunMessage) -> Vec<u8> {
        let base = encode(&build(String::new())).len();
        let bytes = encode(&build("x".repeat(len - base - 5)));
        assert!(
            bytes.len() <= len && bytes.len() > len - 8,
            "{} bytes for {len}",
            bytes.len()
        );
        bytes
    }

    /// A passable message (a `QUERY_RESP`) of about `len` bytes, told apart
    /// from others by `id`.
    fn big_passable(id: usize, len: usize) -> Vec<u8> {
        padded(len, |pad| query_resp(&format!("p-{id}"), pad))
    }

    /// An ordered message of about `len` bytes: a `QUERY_UPDATE` for an even
    /// `id`, a `SERVER_EVENT` for an odd one.
    fn big_ordered(id: usize, len: usize) -> Vec<u8> {
        if id.is_multiple_of(2) {
            padded(len, |pad| query_update(&format!("o-{id}"), pad))
        } else {
            padded(len, |pad| server_event(format!("o-{id}-{pad}")))
        }
    }

    /// A 100-byte message carrying `id`.
    fn small(id: u32) -> Vec<u8> {
        let mut bytes = vec![0u8; 100];
        bytes[..4].copy_from_slice(&id.to_be_bytes());
        bytes
    }

    #[test]
    fn passable_is_true_only_for_the_three_answer_types() {
        let resp = encode(&query_resp("q", "v".to_string()));
        assert!(passable(&resp), "QUERY_RESP");
        assert!(passable(&encode(&TopGunMessage::SearchResp {
            payload: SearchRespPayload {
                request_id: "s".to_string(),
                results: Vec::new(),
                total_count: 0,
                error: None,
            },
        })));
        assert!(passable(&encode(&TopGunMessage::HybridSearchResp {
            payload: HybridSearchRespPayload::default(),
        })));
        // The live snapshot's fold builds `to_vec_named(&Message::QueryResp(..))`
        // and the overflow pair is two `QUERY_RESP`s: one with rows, one with
        // only an error and a code.
        assert!(passable(&encode(&TopGunMessage::QueryResp(
            QueryRespMessage {
                payload: QueryRespPayload {
                    query_id: "q".to_string(),
                    error: Some("Too many".to_string()),
                    code: Some("QUERY_SNAPSHOT_OVERFLOW".to_string()),
                    ..Default::default()
                },
            }
        ))));
        assert!(passable(&encode(&TopGunMessage::QueryResp(
            QueryRespMessage {
                payload: QueryRespPayload {
                    query_id: "q".to_string(),
                    results: vec![QueryResultEntry {
                        key: "k".to_string(),
                        value: rmpv::Value::Nil,
                    }],
                    next_cursor: Some("c".to_string()),
                    has_more: Some(true),
                    merkle_root_hash: Some(7),
                    ..Default::default()
                },
            }
        ))));

        // map16 and map32 headers are read, although the encoder writes a
        // fixmap for every two-entry message.
        assert!(passable(b"\xde\x00\x02\xa4type\xaaQUERY_RESP"));
        assert!(passable(b"\xdf\x00\x00\x00\x02\xa4type\xabSEARCH_RESP"));
        assert_eq!(resp[0], 0x82, "a fixmap of type and payload");

        let ordered = [
            encode(&query_update("q", "v".to_string())),
            encode(&server_event("k".to_string())),
            encode(&TopGunMessage::SearchUpdate {
                payload: SearchUpdatePayload {
                    subscription_id: "s".to_string(),
                    key: "k".to_string(),
                    value: rmpv::Value::Nil,
                    score: 1.0,
                    matched_terms: Vec::new(),
                    change_type: ChangeEventType::ENTER,
                },
            }),
            encode(&TopGunMessage::HybridSearchUpdate {
                payload: HybridSearchUpdatePayload {
                    subscription_id: "s".to_string(),
                    key: "k".to_string(),
                    score: 1.0,
                    method_scores: std::collections::HashMap::new(),
                    value: None,
                    change_type: ChangeEventType::ENTER,
                },
            }),
            encode(&TopGunMessage::OpAck(OpAckMessage {
                payload: OpAckPayload {
                    last_id: "1".to_string(),
                    ..Default::default()
                },
            })),
            encode(&TopGunMessage::Pong(PongData {
                timestamp: 1,
                server_time: 2,
            })),
        ];
        for bytes in &ordered {
            assert!(!passable(bytes), "{:x?}", &bytes[..bytes.len().min(24)]);
        }

        assert!(!passable(&[]));
        assert!(!passable(&[0x80]));
        let header = b"\x82\xa4type\xaaQUERY_RESP";
        for cut in 0..header.len() {
            assert!(!passable(&header[..cut]), "cut at {cut}");
        }
        assert!(passable(header), "nothing past the name is read");
        assert!(!passable(b"\x82\xd9\x04type\xaaQUERY_RESP"), "type as str8");
        assert!(!passable(b"\x82\xa4type\xd9\x0aQUERY_RESP"), "name as str8");
        assert!(!passable(b"\x82\xa4type\xabQUERY_RESPX"));
        assert!(!passable(b"\x82\xa4type\xa9QUERY_RES"));
        assert!(
            !passable(b"\x82\xa7payload\xaaQUERY_RESP"),
            "another first key"
        );
        assert!(!passable(b"\x92\xa4type\xaaQUERY_RESP"), "an array");

        // The payloads of the ordered-message writer tests are never passable,
        // so those tests keep covering ordered messages.
        for seed in 0..251 {
            assert!(!passable(&payload(seed, 4096)), "payload({seed})");
        }
    }

    /// One message as the client sees it: a whole message, or the `i`-th
    /// `CHUNK` of a large one.
    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Seen {
        Whole(String),
        Chunk(String, usize),
    }

    /// Names what the client received: whole messages by the input they
    /// equal, and each `CHUNK` by the large input its sequence rejoins.
    fn label(received: &[Bytes], inputs: &[(&str, &Vec<u8>)]) -> Vec<Seen> {
        let name_of = |bytes: &[u8]| -> String {
            inputs
                .iter()
                .find(|(_, input)| input[..] == bytes[..])
                .map_or_else(|| "?".to_string(), |(name, _)| (*name).to_string())
        };
        let mut seen = Vec::new();
        let mut open: Vec<usize> = Vec::new();
        let mut joined = Vec::new();
        for message in received {
            if message.starts_with(b"\x83\xa4type\xa5CHUNK") {
                let (last, data) = decode_chunk(message);
                joined.extend_from_slice(&data);
                open.push(seen.len());
                seen.push(Seen::Chunk(String::new(), open.len() - 1));
                if last {
                    let name = name_of(&joined);
                    for at in open.drain(..) {
                        if let Seen::Chunk(n, _) = &mut seen[at] {
                            n.clone_from(&name);
                        }
                    }
                    joined.clear();
                }
                continue;
            }
            seen.push(Seen::Whole(name_of(message)));
        }
        assert!(open.is_empty(), "an unfinished CHUNK sequence");
        seen
    }

    fn whole(name: &str) -> Seen {
        Seen::Whole(name.to_string())
    }

    fn chunks(name: &str, count: usize) -> Vec<Seen> {
        (0..count)
            .map(|i| Seen::Chunk(name.to_string(), i))
            .collect()
    }

    /// Runs the chunked writer over `inputs`, all queued before it starts,
    /// and labels the first `count` messages the client reads.
    async fn schedule(inputs: &[(&str, &Vec<u8>)], count: usize) -> Vec<Seen> {
        let queued = inputs
            .iter()
            .map(|(_, bytes)| OutboundMessage::Binary((*bytes).clone()))
            .collect();
        let mut h = harness_queued(false, true, queued).await;
        let got = read_messages(&mut h.client_stream, count, Duration::from_secs(30)).await;
        label(&got, inputs)
    }

    #[tokio::test]
    async fn small_messages_pass_an_answer_between_its_chunks() {
        let p = big_passable(0, 3 * C);
        let (s1, s2) = (small(1), small(2));
        let mut want = chunks("P", 3);
        want.insert(1, whole("s1"));
        want.insert(2, whole("s2"));
        // A shared answer must be scheduled and chunked as the owned one is.
        let mut streams = Vec::new();
        for answer in [
            OutboundMessage::Binary(p.clone()),
            OutboundMessage::Shared(Bytes::from(p.clone())),
        ] {
            let queued = vec![
                answer,
                OutboundMessage::Binary(s1.clone()),
                OutboundMessage::Binary(s2.clone()),
            ];
            let mut h = harness_queued(false, true, queued).await;
            let got = read_messages(&mut h.client_stream, 5, Duration::from_secs(30)).await;
            assert_eq!(label(&got, &[("P", &p), ("s1", &s1), ("s2", &s2)]), want);
            streams.push(got);
        }
        assert!(
            streams[0] == streams[1],
            "a shared answer's stream differs from the owned answer's"
        );
    }

    #[tokio::test]
    async fn nothing_passes_an_ordered_message() {
        let o = big_ordered(0, 3 * C);
        let s1 = small(1);
        let seen = schedule(&[("O", &o), ("s1", &s1)], 4).await;
        let mut want = chunks("O", 3);
        want.push(whole("s1"));
        assert_eq!(seen, want);

        let o = big_ordered(1, 3 * C);
        let seen = schedule(&[("O", &o), ("s1", &s1)], 4).await;
        let mut want = chunks("O", 3);
        want.push(whole("s1"));
        assert_eq!(seen, want, "a SERVER_EVENT");
    }

    #[tokio::test]
    async fn an_ordered_message_waits_for_the_answer_and_holds_what_follows() {
        for id in 0..2 {
            let p = big_passable(0, 3 * C);
            let o = big_ordered(id, 3 * C);
            let s1 = small(1);
            let seen = schedule(&[("P", &p), ("O", &o), ("s1", &s1)], 7).await;
            let mut want = chunks("P", 3);
            want.extend(chunks("O", 3));
            want.push(whole("s1"));
            assert_eq!(seen, want, "ordered message {id}");
        }
    }

    #[tokio::test]
    async fn a_large_shared_message_waits_for_the_answer() {
        for id in 0..2 {
            let p = big_passable(0, 3 * C);
            let o = big_ordered(id, 3 * C);
            let s1 = small(1);
            let queued = vec![
                OutboundMessage::Binary(p.clone()),
                OutboundMessage::Shared(Bytes::from(o.clone())),
                OutboundMessage::Binary(s1.clone()),
            ];
            let mut h = harness_queued(false, true, queued).await;
            let got = read_messages(&mut h.client_stream, 7, Duration::from_secs(30)).await;
            let seen = label(&got, &[("P", &p), ("O", &o), ("s1", &s1)]);
            let mut want = chunks("P", 3);
            want.extend(chunks("O", 3));
            want.push(whole("s1"));
            assert_eq!(seen, want, "shared ordered message {id}");
        }
    }

    #[tokio::test]
    async fn answers_are_sent_one_after_another_in_queue_order() {
        let (p1, p2) = (big_passable(1, 3 * C), big_passable(2, 3 * C));
        let s1 = small(1);
        let seen = schedule(&[("P1", &p1), ("P2", &p2), ("s1", &s1)], 7).await;
        let mut want = chunks("P1", 3);
        want.insert(1, whole("s1"));
        want.extend(chunks("P2", 3));
        assert_eq!(seen, want);

        let p3 = big_passable(3, 3 * C);
        let seen = schedule(&[("P1", &p1), ("P2", &p2), ("P3", &p3), ("s1", &s1)], 10).await;
        let mut want = chunks("P1", 3);
        want.insert(1, whole("s1"));
        want.extend(chunks("P2", 3));
        want.extend(chunks("P3", 3));
        assert_eq!(seen, want, "the waiting list is first in, first out");
    }

    #[tokio::test]
    async fn a_full_waiting_list_stops_dequeuing_until_an_answer_completes() {
        let answers: Vec<Vec<u8>> = (0..=MAX_WAITING_LARGE)
            .map(|id| big_passable(id, 3 * C))
            .collect();
        let names: Vec<String> = (0..answers.len()).map(|id| format!("P{id}")).collect();
        let s1 = small(1);
        let mut inputs: Vec<(&str, &Vec<u8>)> = names
            .iter()
            .map(String::as_str)
            .zip(answers.iter())
            .collect();
        inputs.push(("s1", &s1));
        let seen = schedule(&inputs, 3 * answers.len() + 1).await;
        let at = seen
            .iter()
            .position(|s| *s == whole("s1"))
            .expect("s1 is written");
        let last_of = |name: &str| {
            seen.iter()
                .position(|s| *s == Seen::Chunk(name.to_string(), 2))
                .expect("the answer completes")
        };
        assert!(
            at > last_of("P0"),
            "s1 waits for the first answer: {seen:?}"
        );
        assert!(at < last_of("P1"), "s1 passes the second answer: {seen:?}");
        for (id, name) in names.iter().enumerate().skip(1) {
            assert!(last_of(&names[id - 1]) < last_of(name), "FIFO");
        }
    }

    #[tokio::test]
    async fn a_close_is_written_after_the_answer_and_nothing_after_it() {
        let p = big_passable(0, 3 * C);
        let (s1, s2) = (small(1), small(2));
        let queued = vec![
            OutboundMessage::Binary(p.clone()),
            OutboundMessage::Binary(s1.clone()),
            OutboundMessage::Close(None),
            OutboundMessage::Binary(s2.clone()),
        ];
        let mut h = harness_queued(false, true, queued).await;
        let got = read_until_close(&mut h.client_stream, Duration::from_secs(30)).await;
        let seen = label(&got, &[("P", &p), ("s1", &s1), ("s2", &s2)]);
        let mut want = chunks("P", 3);
        want.insert(1, whole("s1"));
        assert_eq!(seen, want, "s2 is never written");
        let frames = h.tap.frames.lock().clone();
        let close = frames
            .iter()
            .position(|f| f.opcode == OP_CLOSE)
            .expect("the server's Close");
        assert!(frames[close..].iter().all(|f| f.opcode >= 0x8));
    }

    #[tokio::test]
    async fn small_messages_streamed_during_an_answer_are_all_written_in_order() {
        let p = big_passable(0, 3 * C);
        let mut h = harness_queued(false, true, vec![OutboundMessage::Binary(p.clone())]).await;
        let sender = h.tx.clone();
        tokio::spawn(async move {
            for id in 0..300 {
                sender
                    .send(OutboundMessage::Binary(small(id)))
                    .await
                    .expect("queue open");
            }
        });
        let got = read_messages(&mut h.client_stream, 303, Duration::from_secs(10)).await;
        let smalls: Vec<Vec<u8>> = (0..300).map(small).collect();
        let names: Vec<String> = (0..300).map(|id| format!("s{id}")).collect();
        let mut inputs: Vec<(&str, &Vec<u8>)> = vec![("P", &p)];
        inputs.extend(names.iter().map(String::as_str).zip(smalls.iter()));
        let seen = label(&got, &inputs);
        let written: Vec<&Seen> = seen
            .iter()
            .filter(|s| matches!(s, Seen::Whole(_)))
            .collect();
        let want: Vec<Seen> = names.iter().map(|n| whole(n)).collect();
        assert_eq!(
            written,
            want.iter().collect::<Vec<_>>(),
            "every small message, in order"
        );
        assert_eq!(seen[0], Seen::Chunk("P".to_string(), 0));
        assert_eq!(
            seen.iter()
                .filter(|s| matches!(s, Seen::Chunk(n, _) if n == "P"))
                .count(),
            3,
            "the answer completes"
        );
    }

    #[tokio::test]
    async fn an_answer_completes_against_a_producer_that_awaits_a_slot() {
        let p = big_passable(0, 3 * C);
        let h = harness_queued(false, true, vec![OutboundMessage::Binary(p.clone())]).await;
        let mut client_stream = h.client_stream;
        tokio::spawn(async move { while client_stream.next().await.is_some() {} });
        let frames = Arc::clone(&h.tap.frames);
        let sender = h.tx.clone();
        let last_seen = move || {
            frames
                .lock()
                .iter()
                .filter(|f| f.opcode == OP_CONTINUE && f.fin)
                .count()
                >= 3
        };
        let producer = tokio::spawn(async move {
            let mut id = 0;
            while !last_seen() {
                sender
                    .send(OutboundMessage::Binary(small(id)))
                    .await
                    .expect("queue open");
                id += 1;
            }
        });
        tokio::time::timeout(Duration::from_secs(10), producer)
            .await
            .expect("the answer completes within 10 s")
            .expect("the producer does not panic");
        let frames = h.tap.frames.lock().clone();
        let messages = wire_messages(&frames);
        let mut between = 0;
        let mut chunks_seen = 0;
        for message in &messages {
            if message[0] == (OP_BINARY, false, message[0].2) && message.len() == 2 {
                chunks_seen += 1;
                if chunks_seen > 1 {
                    assert!(
                        between <= 256,
                        "{between} small messages between two CHUNKs"
                    );
                }
                between = 0;
            } else if chunks_seen > 0 && chunks_seen < 3 {
                between += 1;
            }
        }
        assert_eq!(chunks_seen, 3, "every CHUNK of the answer");
    }

    /// What a [`RecordingSink`] saw: the frames, in write order.
    type Recorded = Arc<parking_lot::Mutex<Vec<(u8, bool, Bytes)>>>;

    /// A sink that records every frame and, while an answer's `CHUNK`s are
    /// being written, puts one more small message into the writer's queue for
    /// each small message it records, so a gap's drain never finds the queue
    /// empty on its own.
    struct RecordingSink {
        frames: Recorded,
        refill: Option<mpsc::Sender<OutboundMessage>>,
        refills_left: u32,
        next_id: u32,
        in_answer: bool,
        last_header: bool,
    }

    impl Sink<Message> for RecordingSink {
        type Error = ();

        fn poll_ready(self: Pin<&mut Self>, _: &mut TaskContext<'_>) -> Poll<Result<(), ()>> {
            Poll::Ready(Ok(()))
        }

        fn start_send(mut self: Pin<&mut Self>, item: Message) -> Result<(), ()> {
            let frame = match item {
                Message::Frame(frame) => frame,
                Message::Close(_) => {
                    self.frames.lock().push((OP_CLOSE, true, Bytes::new()));
                    return Ok(());
                }
                _ => return Ok(()),
            };
            let opcode = opcode_byte(frame.header().opcode);
            let fin = frame.header().is_final;
            let data = Bytes::copy_from_slice(frame.payload());
            if opcode == OP_BINARY && !fin {
                // A CHUNK's header frame: byte 17 is its `last` flag.
                self.in_answer = true;
                self.last_header = data[17] == 0xc3;
            } else if opcode == OP_CONTINUE && fin && self.last_header {
                self.in_answer = false;
                self.refill = None;
            } else if opcode == OP_BINARY && fin && self.in_answer && self.refills_left > 0 {
                let id = self.next_id;
                if let Some(refill) = &self.refill {
                    refill
                        .try_send(OutboundMessage::Binary(small(id)))
                        .expect("a slot was just freed");
                }
                self.next_id += 1;
                self.refills_left -= 1;
            }
            self.frames.lock().push((opcode, fin, data));
            Ok(())
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut TaskContext<'_>) -> Poll<Result<(), ()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_close(self: Pin<&mut Self>, _: &mut TaskContext<'_>) -> Poll<Result<(), ()>> {
            Poll::Ready(Ok(()))
        }
    }

    /// The messages a recording holds, in write order: a whole message, or a
    /// `CHUNK` sequence rejoined, with the positions of its `CHUNK`s.
    fn recorded_messages(frames: &[(u8, bool, Bytes)]) -> Vec<(Vec<u8>, Vec<usize>)> {
        let mut messages = Vec::new();
        let mut joined = Vec::new();
        let mut at = Vec::new();
        let mut last = false;
        let mut position = 0;
        for (opcode, fin, data) in frames {
            match (*opcode, *fin) {
                (OP_BINARY, false) => last = data[17] == 0xc3,
                (OP_CONTINUE, true) => {
                    joined.extend_from_slice(data);
                    at.push(position);
                    position += 1;
                    if last {
                        messages.push((std::mem::take(&mut joined), std::mem::take(&mut at)));
                    }
                }
                (OP_BINARY, true) => {
                    messages.push((data.to_vec(), Vec::new()));
                    position += 1;
                }
                _ => {}
            }
        }
        messages
    }

    #[tokio::test]
    async fn a_gap_takes_only_the_messages_ready_when_it_began() {
        let p = big_passable(0, 3 * C);
        let (tx, rx) = mpsc::channel(256);
        let stage = writer_stage(&tx);
        tx.try_send(OutboundMessage::Binary(p.clone()))
            .expect("slot");
        for id in 0..255 {
            tx.try_send(OutboundMessage::Binary(small(id)))
                .expect("slot");
        }
        let frames: Recorded = Arc::default();
        let sink = RecordingSink {
            frames: Arc::clone(&frames),
            refill: Some(tx),
            refills_left: 1_000,
            next_id: 255,
            in_answer: false,
            last_header: false,
        };
        let framing = OutboundFraming::new(&ConnectionConfig::default(), true);
        tokio::time::timeout(
            Duration::from_secs(10),
            outbound_task(sink, rx, framing, stage, CancellationToken::new()),
        )
        .await
        .expect("the writer ends once every sender is gone");

        let frames = frames.lock().clone();
        let messages = recorded_messages(&frames);
        let answer = messages
            .iter()
            .find(|(_, at)| !at.is_empty())
            .expect("the answer");
        assert!(answer.0 == p, "the answer rejoins");
        assert_eq!(answer.1.len(), 3, "every CHUNK of the answer");
        let gaps: Vec<usize> = answer.1.windows(2).map(|w| w[1] - w[0] - 1).collect();
        assert_eq!(gaps[0], 255, "the first gap takes the 255 ready messages");
        assert!(gaps.iter().all(|&g| g <= 256), "gaps {gaps:?}");
        let ids: Vec<u32> = messages
            .iter()
            .filter(|(_, at)| at.is_empty())
            .map(|(bytes, _)| u32::from_be_bytes(bytes[..4].try_into().expect("four bytes")))
            .collect();
        let total = u32::try_from(ids.len()).expect("fits");
        assert_eq!(
            ids,
            (0..total).collect::<Vec<_>>(),
            "each small message once, in order"
        );
        assert!(total > 255, "refills were written");
    }

    #[tokio::test]
    async fn chunked_writer_answers_ping_between_the_chunks_of_an_answer() {
        let mut h = harness_with(true, true).await;
        let big = big_passable(0, 4_400_000);
        h.tx.send(OutboundMessage::Binary(big.clone()))
            .await
            .expect("queue open");
        let k = big.len().div_ceil(C);
        let mut client_stream = h.client_stream;
        let reader = tokio::spawn(async move {
            read_messages(&mut client_stream, k, Duration::from_secs(10)).await
        });
        tokio::time::timeout(Duration::from_secs(10), &mut h.tap.held)
            .await
            .expect("the first CHUNK within 10 s")
            .expect("tap alive");
        h.client_sink
            .send(Message::Ping(Bytes::from_static(b"mid-answer")))
            .await
            .expect("ping sent");
        tokio::time::sleep(Duration::from_millis(100)).await;
        h.tap.release.notify_one();

        let got = reader.await.expect("the client reader does not panic");
        rejoin_chunks(&got, &big);
        let frames = h.tap.frames.lock().clone();
        let pong = frames
            .iter()
            .position(|f| f.opcode == OP_PONG && f.control == b"mid-answer")
            .expect("a Pong with the Ping's payload");
        let last = frames
            .iter()
            .rposition(|f| f.opcode == OP_CONTINUE && f.fin)
            .expect("the last CHUNK's data frame");
        assert!(pong < last, "the Pong came after the last CHUNK");
    }

    /// One input of the order property.
    #[derive(Debug, Clone)]
    enum Input {
        Small(usize),
        Passable(usize),
        Ordered(usize),
        Close,
    }

    /// Runs the chunked writer over `inputs`, all queued at once, and
    /// returns the queue positions of the messages in the order their last
    /// frame was written, and whether a Close was written last.
    fn run_inputs(inputs: &[Input]) -> (Vec<usize>, Vec<Vec<u8>>, bool) {
        let bytes: Vec<Vec<u8>> = inputs
            .iter()
            .enumerate()
            .map(|(id, input)| match input {
                Input::Small(len) => {
                    let mut b = vec![0u8; (*len).max(4)];
                    b[..4].copy_from_slice(&u32::try_from(id).expect("fits").to_be_bytes());
                    b
                }
                Input::Passable(len) => big_passable(id, *len),
                Input::Ordered(len) => big_ordered(id, *len),
                Input::Close => Vec::new(),
            })
            .collect();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let frames: Recorded = Arc::default();
        rt.block_on(async {
            let (tx, rx) = mpsc::channel(256);
            for (input, b) in inputs.iter().zip(&bytes) {
                let msg = match input {
                    Input::Close => OutboundMessage::Close(None),
                    _ => OutboundMessage::Binary(b.clone()),
                };
                tx.try_send(msg).expect("slot");
            }
            let stage = writer_stage(&tx);
            drop(tx);
            let sink = RecordingSink {
                frames: Arc::clone(&frames),
                refill: None,
                refills_left: 0,
                next_id: 0,
                in_answer: false,
                last_header: false,
            };
            let framing = OutboundFraming::new(&ConnectionConfig::default(), true);
            outbound_task(sink, rx, framing, stage, CancellationToken::new()).await;
        });
        let frames = frames.lock().clone();
        let closed_last = frames
            .last()
            .is_some_and(|(opcode, _, _)| *opcode == OP_CLOSE)
            || inputs.iter().all(|i| !matches!(i, Input::Close));
        let index: Lookup<&[u8], usize> = bytes
            .iter()
            .enumerate()
            .filter(|(id, _)| !matches!(inputs[*id], Input::Close))
            .map(|(id, b)| (&b[..], id))
            .collect();
        let order = recorded_messages(&frames)
            .iter()
            .map(|(b, _)| {
                *index
                    .get(&b[..])
                    .expect("a written message equals an input")
            })
            .collect();
        (order, bytes, closed_last)
    }

    #[test]
    fn the_writer_keeps_every_order_but_small_after_answer() {
        use proptest::prelude::*;
        use proptest::test_runner::{Config, TestRunner};
        let input = prop_oneof![
            4 => (1usize..=200).prop_map(Input::Small),
            2 => ((C + 1)..=(5 * C)).prop_map(Input::Passable),
            2 => ((C + 1)..=(5 * C)).prop_map(Input::Ordered),
        ];
        let strategy = (
            proptest::collection::vec(input, 1..=24),
            proptest::option::of(0usize..=24),
        );
        let mut runner = TestRunner::new(Config {
            cases: 512,
            ..Config::default()
        });
        runner
            .run(&strategy, |(mut inputs, close_at)| {
                if let Some(at) = close_at {
                    inputs.insert(at.min(inputs.len()), Input::Close);
                }
                let close = inputs.iter().position(|i| matches!(i, Input::Close));
                let (order, bytes, closed_last) = run_inputs(&inputs);
                let before_close = |id: usize| close.is_none_or(|c| id < c);
                let mut want: Vec<usize> = (0..inputs.len())
                    .filter(|&id| !matches!(inputs[id], Input::Close) && before_close(id))
                    .collect();
                let mut got = order.clone();
                got.sort_unstable();
                want.sort_unstable();
                prop_assert_eq!(got, want, "every message before a Close, once; none after");
                prop_assert!(closed_last, "the Close is written last");
                let done: Lookup<usize, usize> =
                    order.iter().enumerate().map(|(at, &id)| (id, at)).collect();
                for &a in &order {
                    for &b in &order {
                        if a < b && done[&b] < done[&a] {
                            let ok =
                                passable(&bytes[a]) && bytes[a].len() > C && bytes[b].len() <= C;
                            prop_assert!(ok, "{} passed {} in {:?}", b, a, inputs);
                        }
                    }
                }
                Ok(())
            })
            .expect("the order rule holds");
    }

    #[tokio::test]
    async fn whole_message_writer_keeps_the_legacy_frames_for_an_answer() {
        let mut h = harness(false).await;
        let big = big_passable(0, 4_400_000);
        let small_one = payload(2, 10);
        for bytes in [&big, &small_one] {
            h.tx.send(OutboundMessage::Binary(bytes.clone()))
                .await
                .expect("queue open");
        }
        h.tx.send(OutboundMessage::Close(None))
            .await
            .expect("queue open");
        let got = read_until_close(&mut h.client_stream, Duration::from_secs(30)).await;
        assert_eq!(got.len(), 2, "whole messages, no CHUNK");
        assert!(got[0][..] == big[..] && got[1][..] == small_one[..]);
        let frames = h.tap.frames.lock().clone();
        assert_eq!(
            wire_messages(&frames),
            vec![expected_shapes(big.len()), expected_shapes(10)]
        );
    }

    #[tokio::test]
    async fn a_tuned_client_socket_carries_bytes_both_ways() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let mut client = tokio::net::TcpStream::connect(addr).await.expect("connect");
        let (mut server, _) = listener.accept().await.expect("accept");
        tune_client_socket(&mut server);
        assert!(server.nodelay().expect("read the option"));
        #[cfg(target_os = "linux")]
        assert_eq!(
            socket2::SockRef::from(&server)
                .tcp_notsent_lowat()
                .expect("read the option"),
            CLIENT_NOTSENT_LOWAT
        );
        server.write_all(b"down").await.expect("write");
        client.write_all(b"up").await.expect("write");
        let mut down = [0u8; 4];
        let mut up = [0u8; 2];
        client.read_exact(&mut down).await.expect("read");
        server.read_exact(&mut up).await.expect("read");
        assert_eq!((&down, &up), (b"down", b"up"));
    }

    // ---- A re-snapshot holds its registration's updates until its last CHUNK (TG-LIVE-004) ----

    /// A re-snapshot longer than two `CHUNK`s, with an update of its
    /// registration staged behind it and small messages queued after it: the
    /// update reaches the wire only after the re-snapshot's last `CHUNK`.
    #[tokio::test]
    async fn a_held_update_is_written_after_the_last_chunk_of_its_resnapshot() {
        use crate::query::delta_buffer::DeltaBuffer;
        use crate::query::window::LiveWindow;
        use crate::service::domain::query::QuerySubscription;

        let (tx, rx) = mpsc::channel(256);
        let (requests, _requests_rx) = mpsc::unbounded_channel();
        let stage = Arc::new(DeltaStage::new(
            ConnectionId(0),
            tx.downgrade(),
            Arc::default(),
            requests,
        ));
        let sub = Arc::new(QuerySubscription {
            query_id: "held".to_string(),
            connection_id: ConnectionId(0),
            map_name: "m".to_string(),
            query: topgun_core::messages::base::Query::default(),
            live_window: Arc::new(LiveWindow::new(Vec::new(), None)),
            fields: None,
            delta_buffer: Arc::new(DeltaBuffer::new(4)),
        });
        stage.install(&sub);
        stage.mark(&sub);
        let registration = stage.end_drop(&sub).expect("a stream");
        let resp = big_passable(0, 3 * C);
        stage.hold_until_written(registration, resp.len());
        tx.try_send(OutboundMessage::Resnapshot {
            bytes: resp,
            registration,
        })
        .expect("slot");
        for id in 0..4 {
            tx.try_send(OutboundMessage::Binary(small(id)))
                .expect("slot");
        }
        let value = Bytes::from(rmp_serde::to_vec_named(&rmpv::Value::from(7)).expect("encodes"));
        stage.push(&tx, &sub, [("k", ChangeEventType::UPDATE, value, None)]);
        assert_eq!(stage.entries(), 1, "held until the re-snapshot is written");

        let frames: Recorded = Arc::default();
        let sink = RecordingSink {
            frames: Arc::clone(&frames),
            refill: None,
            refills_left: 0,
            next_id: 0,
            in_answer: false,
            last_header: false,
        };
        let framing = OutboundFraming::new(&ConnectionConfig::default(), true);
        let writer = tokio::spawn(outbound_task(
            sink,
            rx,
            framing,
            Arc::clone(&stage),
            CancellationToken::new(),
        ));
        let is_update = |bytes: &[u8]| {
            matches!(
                rmp_serde::from_slice::<TopGunMessage>(bytes),
                Ok(TopGunMessage::QueryUpdate { .. })
            )
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            while !recorded_messages(&frames.lock())
                .iter()
                .any(|(m, _)| is_update(m))
            {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("the update is written once the hold ends");
        drop(tx);
        tokio::time::timeout(Duration::from_secs(10), writer)
            .await
            .expect("the writer ends")
            .expect("join");

        let messages = recorded_messages(&frames.lock());
        let resp_at = messages
            .iter()
            .position(|(_, chunks)| !chunks.is_empty())
            .expect("the re-snapshot went out as CHUNKs");
        let update_at = messages
            .iter()
            .position(|(m, _)| is_update(m))
            .expect("the update");
        assert!(
            messages[resp_at].1.len() > 2,
            "more than two CHUNKs, so a gap lies between them"
        );
        assert!(
            update_at > resp_at,
            "the update was written before the re-snapshot's last CHUNK"
        );
        assert!(
            messages[..resp_at].iter().any(|(m, _)| !is_update(m)),
            "small messages passed the re-snapshot, so its gaps were taken"
        );
    }

    /// What an [`ExitSink`] does with the items it is handed.
    #[derive(Debug, Clone, Copy)]
    enum ExitSinkMode {
        Accept,
        ErrorOn(usize),
        PanicOn(usize),
        NeverReady,
    }

    /// For each item handed to an [`ExitSink`]: whether it was a `Close`, and
    /// whether the connection's token was cancelled when it was handed.
    type ExitSeen = Arc<parking_lot::Mutex<Vec<(bool, bool)>>>;

    struct ExitSink {
        mode: ExitSinkMode,
        handed: usize,
        token: CancellationToken,
        seen: ExitSeen,
        parked: Arc<std::sync::atomic::AtomicBool>,
        /// Whether the close of the write half never completes.
        hang_close: bool,
        /// Set once the writer is parked on a close that never completes.
        closing: Arc<std::sync::atomic::AtomicBool>,
    }

    impl Sink<Message> for ExitSink {
        type Error = ();

        fn poll_ready(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), ()>> {
            if matches!(self.mode, ExitSinkMode::NeverReady) {
                self.parked.store(true, Ordering::SeqCst);
                return std::task::Poll::Pending;
            }
            std::task::Poll::Ready(Ok(()))
        }

        fn start_send(mut self: std::pin::Pin<&mut Self>, item: Message) -> Result<(), ()> {
            self.handed += 1;
            let entry = (matches!(item, Message::Close(_)), self.token.is_cancelled());
            self.seen.lock().push(entry);
            match self.mode {
                ExitSinkMode::ErrorOn(n) if n == self.handed => Err(()),
                ExitSinkMode::PanicOn(n) if n == self.handed => panic!("writer test sink panics"),
                _ => Ok(()),
            }
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), ()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_close(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), ()>> {
            if self.hang_close {
                self.closing.store(true, Ordering::SeqCst);
                return std::task::Poll::Pending;
            }
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// One arm of [`every_writer_exit_cancels_its_connection`].
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum ExitArm {
        /// The sink errors on the first message.
        ErrorFirst,
        /// The sink errors on the second of two messages enqueued together.
        ErrorInDrain,
        /// The sink panics on its first message.
        Panic,
        /// A `Close` is queued and written.
        Close,
        /// Every sender is dropped.
        SendersGone,
        /// The writer is aborted while parked on a sink that never takes.
        Abort,
        /// The sink errors on the first message, and its close never
        /// completes.
        ErrorHangingClose,
        /// A `Close` is queued and written, and the close never completes.
        CloseHangingClose,
    }

    /// Runs one exit arm on a current-thread runtime. The token is checked to
    /// be uncancelled at the named points before the exit, and cancelled after
    /// it (for a close that never completes, while the writer is parked on it).
    #[allow(clippy::too_many_lines)]
    async fn writer_exit_arm(arm: ExitArm, chunked: bool) {
        let ctx = format!("{arm:?}, chunked={chunked}");
        let mode = match arm {
            ExitArm::ErrorFirst | ExitArm::ErrorHangingClose => ExitSinkMode::ErrorOn(1),
            ExitArm::ErrorInDrain => ExitSinkMode::ErrorOn(2),
            ExitArm::Panic => ExitSinkMode::PanicOn(1),
            ExitArm::Close | ExitArm::CloseHangingClose | ExitArm::SendersGone => {
                ExitSinkMode::Accept
            }
            ExitArm::Abort => ExitSinkMode::NeverReady,
        };
        let token = CancellationToken::new();
        let seen: ExitSeen = Arc::default();
        let parked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let closing = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hanging = matches!(arm, ExitArm::ErrorHangingClose | ExitArm::CloseHangingClose);
        let sink = ExitSink {
            mode,
            handed: 0,
            token: token.clone(),
            seen: Arc::clone(&seen),
            parked: Arc::clone(&parked),
            hang_close: hanging,
            closing: Arc::clone(&closing),
        };
        let (tx, rx) = mpsc::channel(16);
        let framing = OutboundFraming::new(&ConnectionConfig::default(), chunked);
        let writer = tokio::spawn(outbound_task(
            sink,
            rx,
            framing,
            writer_stage(&tx),
            token.clone(),
        ));

        // On this current-thread runtime the writer runs until it awaits its
        // empty queue, and only then does this task run again.
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(
            !writer.is_finished(),
            "{ctx}: the writer ended on an empty queue"
        );
        assert!(
            seen.lock().is_empty(),
            "{ctx}: the writer wrote before any enqueue"
        );
        assert!(
            !token.is_cancelled(),
            "{ctx}: cancelled while the writer is parked on its queue"
        );

        let message = || OutboundMessage::Binary(vec![1, 2, 3]);
        match arm {
            ExitArm::ErrorFirst | ExitArm::Panic => {
                tx.try_send(message()).expect("slot");
            }
            ExitArm::ErrorHangingClose | ExitArm::CloseHangingClose => {
                let msg = if arm == ExitArm::ErrorHangingClose {
                    message()
                } else {
                    OutboundMessage::Close(Some("bye".to_string()))
                };
                tx.try_send(msg).expect("slot");
                tokio::time::timeout(Duration::from_secs(5), async {
                    while !closing.load(Ordering::SeqCst) {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap_or_else(|_| panic!("{ctx}: the writer never reached the close"));
                // The writer is still parked on its close: the connection must
                // already be cancelled.
                assert!(!writer.is_finished(), "{ctx}: the close completed");
                assert!(
                    token.is_cancelled(),
                    "{ctx}: not cancelled while the writer is parked on its close"
                );
                writer.abort();
            }
            ExitArm::ErrorInDrain => {
                // No await between the two, so the writer finds the second in
                // its `try_recv` drain.
                tx.try_send(message()).expect("slot");
                tx.try_send(message()).expect("slot");
            }
            ExitArm::Close => {
                tx.try_send(OutboundMessage::Close(Some("bye".to_string())))
                    .expect("slot");
            }
            ExitArm::SendersGone => {}
            ExitArm::Abort => {
                tx.try_send(message()).expect("slot");
                tokio::time::timeout(Duration::from_secs(5), async {
                    while !parked.load(Ordering::SeqCst) {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap_or_else(|_| panic!("{ctx}: the writer never reached the sink"));
                assert!(
                    !token.is_cancelled(),
                    "{ctx}: cancelled while the writer is parked on the sink"
                );
                writer.abort();
            }
        }
        // The arms that end by the queue's end must drop every sender; the
        // others drop theirs only after the writer ended, so the queue's end
        // cannot be what ended it.
        let tx = (arm != ExitArm::SendersGone).then_some(tx);

        let joined = tokio::time::timeout(Duration::from_secs(5), writer)
            .await
            .unwrap_or_else(|_| panic!("{ctx}: the writer did not end"));
        match arm {
            ExitArm::Panic => assert!(
                joined.as_ref().is_err_and(tokio::task::JoinError::is_panic),
                "{ctx}: {joined:?}"
            ),
            ExitArm::Abort | ExitArm::ErrorHangingClose | ExitArm::CloseHangingClose => assert!(
                joined
                    .as_ref()
                    .is_err_and(tokio::task::JoinError::is_cancelled),
                "{ctx}: {joined:?}"
            ),
            _ => assert!(joined.is_ok(), "{ctx}: {joined:?}"),
        }
        let seen = seen.lock().clone();
        match arm {
            ExitArm::ErrorInDrain => {
                assert_eq!(seen.len(), 2, "{ctx}: {seen:?}");
                assert!(
                    !seen[1].1,
                    "{ctx}: cancelled before the second message was handed"
                );
            }
            ExitArm::Close | ExitArm::CloseHangingClose => {
                assert!(seen.iter().any(|(close, _)| *close), "{ctx}: {seen:?}");
            }
            ExitArm::SendersGone => assert!(seen.iter().all(|(close, _)| !close), "{ctx}"),
            _ => {}
        }
        assert!(
            token.is_cancelled(),
            "{ctx}: the writer ended and its connection was not cancelled"
        );
        drop(tx);
    }

    /// Every way the writer task can end cancels its connection's token
    /// (`TG-LIVE-003`): a write error (also the one met in the `try_recv`
    /// drain, which leaves without closing the sink), a panic, a written
    /// `Close`, the end of the queue, and an abort. On the exits that close
    /// the write half, the token is cancelled before that close, so a close
    /// that never completes does not hold the connection.
    ///
    /// Each arm runs on its own current-thread runtime, and every arm runs
    /// before the test fails, so a red run names each arm that failed.
    #[test]
    fn every_writer_exit_cancels_its_connection() {
        let mut arms = vec![
            (ExitArm::ErrorInDrain, false),
            (ExitArm::SendersGone, false),
        ];
        for chunked in [false, true] {
            for arm in [
                ExitArm::ErrorFirst,
                ExitArm::Panic,
                ExitArm::Close,
                ExitArm::Abort,
                ExitArm::ErrorHangingClose,
                ExitArm::CloseHangingClose,
            ] {
                arms.push((arm, chunked));
            }
        }
        let failures: Vec<String> = arms
            .into_iter()
            .filter_map(|(arm, chunked)| {
                let run = std::thread::spawn(move || {
                    tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("runtime")
                        .block_on(writer_exit_arm(arm, chunked));
                })
                .join();
                // Every assertion message of an arm names the arm.
                run.err().map(|panic| {
                    panic
                        .downcast_ref::<String>()
                        .cloned()
                        .or_else(|| panic.downcast_ref::<&str>().map(ToString::to_string))
                        .unwrap_or_else(|| format!("{arm:?}, chunked={chunked}: a panic"))
                })
            })
            .collect();
        assert!(failures.is_empty(), "failed arms: {failures:#?}");
    }

    /// One cell of
    /// [`a_connection_whose_writer_fails_is_torn_down_with_its_subscriptions`]:
    /// a real socket whose writer breaks while its client keeps pinging. Every
    /// condition of the teardown is required within its bound after arming; a
    /// cell that misses one returns the connection's state.
    #[allow(clippy::too_many_lines)]
    async fn writer_fault_cell(mode: writer_fault::FaultMode, chunked: bool) -> Result<(), String> {
        use crate::network::connection::ConnectionRegistry;
        use crate::query::delta_buffer::DeltaBuffer;
        use crate::query::window::LiveWindow;
        use crate::service::domain::crdt::broadcast_server_event;
        use crate::service::domain::query::{QueryRegistry, QuerySubscription};
        use crate::service::domain::search::{SearchSubscription, SubscriptionRegistry};
        use topgun_core::messages::base::Query;
        use topgun_core::messages::search::SearchOptions;
        use topgun_core::messages::PingData;
        use topgun_core::messages::{ServerEventPayload, ServerEventType};
        use topgun_core::{LWWRecord, ORMapRecord, Timestamp};

        let ctx = format!("{mode:?}, chunked={chunked}");
        let registry = Arc::new(ConnectionRegistry::new());
        let query_registry = Arc::new(QueryRegistry::new());
        let search_registry = Arc::new(SubscriptionRegistry::<SearchSubscription>::new());
        let state = AppState {
            registry: Arc::clone(&registry),
            query_registry: Some(Arc::clone(&query_registry)),
            search_registry: Some(Arc::clone(&search_registry)),
            ..AppState::for_test()
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("local addr");
        let app = axum::Router::new()
            .route("/ws", axum::routing::get(ws_upgrade_handler))
            .with_state(state);
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let query = if chunked { "?tg_chunks=1" } else { "" };
        let (client, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws{query}"))
            .await
            .expect("connect");
        let handle = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if let Some(handle) = registry.connections().into_iter().next() {
                    return handle;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{ctx}: S was never registered"));
        let id = handle.id;

        for (query_id, map) in [("q-lww", "lww"), ("q-or", "orm")] {
            let query = Query::default();
            let live_window = Arc::new(LiveWindow::new(
                query.sort.clone().unwrap_or_default(),
                query.limit,
            ));
            query_registry.register(QuerySubscription {
                query_id: query_id.to_string(),
                connection_id: id,
                map_name: map.to_string(),
                query,
                live_window,
                fields: None,
                delta_buffer: Arc::new(DeltaBuffer::new(64)),
            });
        }
        search_registry.register(SearchSubscription::new(
            "s-lww".to_string(),
            id,
            "lww".to_string(),
            "hello".to_string(),
            SearchOptions::default(),
        ));
        assert_eq!(query_registry.subscription_count(), 2, "{ctx}");

        let fired = writer_fault::arm_writer_fault(
            &handle.stage,
            writer_fault::WriterFault {
                mode,
                after_frames: 1,
            },
        );
        let armed_at = tokio::time::Instant::now();

        // W: the production fan-out, alternating a staged LWW event and an
        // owed OR-Map event.
        let w = {
            let query_registry = Arc::clone(&query_registry);
            let registry = Arc::clone(&registry);
            tokio::spawn(async move {
                for i in 0u32.. {
                    let timestamp = Timestamp {
                        millis: 1_700_000_000_000 + u64::from(i),
                        counter: 0,
                        node_id: "w".to_string(),
                    };
                    let payload = if i % 2 == 0 {
                        ServerEventPayload {
                            map_name: "lww".to_string(),
                            event_type: ServerEventType::PUT,
                            key: format!("k{i}"),
                            record: Some(LWWRecord {
                                value: Some(rmpv::Value::from(i)),
                                timestamp,
                                ttl_ms: None,
                            }),
                            or_record: None,
                            or_tag: None,
                        }
                    } else {
                        let tag = format!("t{i}");
                        ServerEventPayload {
                            map_name: "orm".to_string(),
                            event_type: ServerEventType::OR_ADD,
                            key: format!("k{i}"),
                            record: None,
                            or_record: Some(ORMapRecord {
                                value: rmpv::Value::from(i),
                                timestamp,
                                tag: tag.clone(),
                                ttl_ms: None,
                            }),
                            or_tag: Some(tag),
                        }
                    };
                    broadcast_server_event(&query_registry, &registry, &payload, None)
                        .expect("encodes");
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
        };

        // S's client keeps pinging, and a separate task records how its
        // stream ended. Both stop quietly once the socket closes.
        let (mut client_sink, mut client_stream) = client.split();
        let pinger = tokio::spawn(async move {
            let ping = rmp_serde::to_vec_named(&TopGunMessage::Ping(PingData { timestamp: 0 }))
                .expect("encodes");
            loop {
                if client_sink
                    .send(Message::Binary(ping.clone().into()))
                    .await
                    .is_err()
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        });
        let ended: Arc<parking_lot::Mutex<Option<String>>> = Arc::default();
        let reader = {
            let ended = Arc::clone(&ended);
            tokio::spawn(async move {
                let how = loop {
                    match client_stream.next().await {
                        None => break "end".to_string(),
                        Some(Err(error)) => break format!("error: {error}"),
                        Some(Ok(Message::Close(frame))) => break format!("close: {frame:?}"),
                        Some(Ok(_)) => {}
                    }
                };
                *ended.lock() = Some(how);
            })
        };

        let state_line = || {
            format!(
                "{ctx}: registered={}, cancelled={}, owed_closed={}, subscriptions={}, \
                 search_subscriptions={}, seam_fired={}, client_stream={:?}",
                registry.get(id).is_some(),
                handle.is_cancelled(),
                handle.owed_closed(),
                query_registry.subscription_count(),
                search_registry.get_subscriptions_for_map("lww").len(),
                fired.load(Ordering::SeqCst),
                ended.lock().clone(),
            )
        };
        let torn_down = || {
            fired.load(Ordering::SeqCst) == 1
                && registry.get(id).is_none()
                && query_registry.subscription_count() == 0
                && search_registry.get_subscriptions_for_map("lww").is_empty()
                && handle.is_cancelled()
                && !handle.owed_closed()
                && ended.lock().is_some()
        };
        // A writer parked on a close that never completes is joined only after
        // the teardown's 2 s join timeout, so that cell is torn down later; its
        // cancel is still required within 2 s.
        let bound = if mode == writer_fault::FaultMode::ErrorHangingClose {
            Duration::from_secs(5)
        } else {
            Duration::from_secs(2)
        };
        let mut cancelled_at = None;
        loop {
            if cancelled_at.is_none() && handle.is_cancelled() {
                cancelled_at = Some(armed_at.elapsed());
            }
            if torn_down() || armed_at.elapsed() >= bound {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let outcome = if torn_down() && cancelled_at.is_some_and(|at| at <= Duration::from_secs(2))
        {
            Ok(())
        } else {
            Err(format!(
                "{} (bound {bound:?}, cancelled at {cancelled_at:?})",
                state_line()
            ))
        };
        w.abort();
        pinger.abort();
        reader.abort();
        server.abort();
        outcome
    }

    /// A client connection whose writer panics or meets a write error while
    /// its read side works and its client keeps pinging is torn down with its
    /// LWW, OR-Map and search registrations within 2 s, and its client's
    /// stream ends (`TG-LIVE-003`). When the close of the failed write half
    /// never completes, the connection is still cancelled within 2 s and torn
    /// down once the teardown's 2 s writer join gives up, within 5 s.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_connection_whose_writer_fails_is_torn_down_with_its_subscriptions() {
        let mut failures = Vec::new();
        for mode in [
            writer_fault::FaultMode::Panic,
            writer_fault::FaultMode::Error,
            writer_fault::FaultMode::ErrorHangingClose,
        ] {
            for chunked in [false, true] {
                if let Err(state) = writer_fault_cell(mode, chunked).await {
                    failures.push(state);
                }
            }
        }
        assert!(
            failures.is_empty(),
            "not torn down within the bound after arming the fault: {failures:#?}"
        );
    }

    /// A writer that ended by a panic is logged at `ERROR` with its connection
    /// once the teardown joins it; a writer that ended cleanly is not.
    #[test]
    fn a_writer_panic_is_logged_at_error_with_its_connection() {
        use tracing_subscriber::layer::SubscriberExt;

        #[derive(Clone, Default)]
        struct Errors(Arc<parking_lot::Mutex<Vec<String>>>);
        struct Fields(String);
        impl tracing::field::Visit for Fields {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                use std::fmt::Write as _;
                let _ = write!(self.0, "{}={value:?} ", field.name());
            }
        }
        impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Errors {
            fn on_event(
                &self,
                event: &tracing::Event<'_>,
                _: tracing_subscriber::layer::Context<'_, S>,
            ) {
                if *event.metadata().level() == tracing::Level::ERROR {
                    let mut fields = Fields(String::new());
                    event.record(&mut fields);
                    self.0.lock().push(fields.0);
                }
            }
        }

        let errors = Errors::default();
        let _guard =
            tracing::subscriber::set_default(tracing_subscriber::registry().with(errors.clone()));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let clean = tokio::spawn(async {});
            join_outbound_with_timeout(clean, ConnectionId(41)).await;
            assert!(errors.0.lock().is_empty(), "{:?}", errors.0.lock());
            let panicked = tokio::spawn(async { panic!("writer test panic") });
            join_outbound_with_timeout(panicked, ConnectionId(42)).await;
        });
        let logged = errors.0.lock().clone();
        assert_eq!(logged.len(), 1, "{logged:?}");
        assert!(logged[0].contains("conn_id=ConnectionId(42)"), "{logged:?}");
        assert!(logged[0].contains("writer test panic"), "{logged:?}");
    }
}

/// The end of a connection whose requests are still in flight (`TG-WS-005`),
/// over a real socket with the real services.
#[cfg(test)]
mod close_tests {
    use std::sync::atomic::AtomicUsize;
    use std::task::{Context, Poll};
    use std::time::Duration;

    use tokio::sync::watch;
    use topgun_core::messages::{
        AuthMessage, BatchMessage, CounterRequestPayload, JournalSubscribeData, LockRequestPayload,
        MerkleReqBucketMessage, MerkleReqBucketPayload, ORMapMerkleReqBucket,
        ORMapMerkleReqBucketPayload, ORMapSyncInit, Query, QuerySubMessage, QuerySubPayload,
        SearchSubPayload, SyncInitMessage, TopicSubPayload,
    };
    use topgun_core::{SystemClock, Timestamp, HLC};
    use tower::{Service, ServiceExt};

    use super::*;
    use crate::cluster::state::ClusterState;
    use crate::cluster::types::ClusterConfig;
    use crate::network::connection::ConnectionRegistry;
    use crate::network::rate_limit::SubjectBudgets;
    use crate::network::NetworkConfig;
    use crate::service::config::ServerConfig;
    use crate::service::dispatch::{DispatchConfig, EnqueueKind};
    use crate::service::domain::coordination_lock::{LockOutcome, LockRegistry};
    use crate::service::domain::counter::CounterRegistry;
    use crate::service::domain::index::IndexObserverFactory;
    use crate::service::domain::journal::JournalStore;
    use crate::service::domain::messaging::TopicRegistry;
    use crate::service::domain::query::QueryRegistry;
    use crate::service::domain::search::{HybridSearchRegistry, SearchRegistry};
    use crate::service::domain::{
        CoordinationService, MessagingService, PersistenceService, QueryService, SearchService,
        SyncService,
    };
    use crate::service::middleware::pipeline::build_operation_pipeline;
    use crate::service::operation::{service_names, OperationContext};
    use crate::service::router::OperationRouter;
    use crate::storage::datastores::NullDataStore;
    use crate::storage::factory::RecordStoreFactory;
    use crate::storage::impls::StorageConfig;
    use crate::storage::map_data_store::{DurableMerkleIndex, MapDataStore, MerkleSession};

    /// The bound of every wait. The teardown takes 2 s on its own, for the
    /// writer whose channel the registered handle keeps open.
    const BOUND: Duration = Duration::from_secs(10);

    /// The op budget of each caller.
    const BURST: u32 = 10_000;

    type Client = WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

    /// Stops every request in its handler while closed. The requests behind it
    /// wait in their worker's inbox.
    struct Gate {
        open: watch::Sender<bool>,
        /// Requests whose handler ended, served or dropped by the timeout.
        ended: AtomicUsize,
        /// Requests the service behind the gate has served.
        served: AtomicUsize,
        /// How long the service takes for each request.
        takes: parking_lot::Mutex<Duration>,
        /// What answers every request in place of the service, if set.
        fault: parking_lot::Mutex<Option<Fault>>,
    }

    type Fault = fn() -> Result<OperationResponse, OperationError>;

    #[derive(Clone)]
    struct Gated<S> {
        service: S,
        gate: Arc<Gate>,
    }

    struct CountsItsEnd(Arc<Gate>);

    impl Drop for CountsItsEnd {
        fn drop(&mut self) {
            self.0.ended.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl<S> Service<Operation> for Gated<S>
    where
        S: Service<Operation, Response = OperationResponse, Error = OperationError>
            + Clone
            + Send
            + 'static,
        S::Future: Send,
    {
        type Response = OperationResponse;
        type Error = OperationError;
        type Future = std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<OperationResponse, OperationError>> + Send>,
        >;

        fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, op: Operation) -> Self::Future {
            let (service, gate) = (self.service.clone(), Arc::clone(&self.gate));
            Box::pin(async move {
                let _end = CountsItsEnd(Arc::clone(&gate));
                let mut open = gate.open.subscribe();
                let _ = open.wait_for(|open| *open).await;
                let takes = *gate.takes.lock();
                if !takes.is_zero() {
                    tokio::time::sleep(takes).await;
                }
                let fault = *gate.fault.lock();
                let result = match fault {
                    Some(fault) => fault(),
                    None => service.oneshot(op).await,
                };
                gate.served.fetch_add(1, Ordering::SeqCst);
                result
            })
        }
    }

    /// Counts the sync sessions built: a request that finds its connection's
    /// session builds none, which is how a test sees that one is left.
    #[derive(Default)]
    struct CountsBuilds(AtomicUsize);

    impl DurableMerkleIndex for CountsBuilds {
        fn build_session(&self, _: &str, _: &dyn MapDataStore) -> anyhow::Result<MerkleSession> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(MerkleSession {
                lww_nodes: HashMap::new(),
                ormap_nodes: HashMap::new(),
                lww_root: 0,
                ormap_root: 0,
                leaf_keys_by_path: HashMap::new(),
            })
        }
    }

    /// The secret of a server that verifies tokens.
    const SECRET: &str = "close-test-secret";

    struct Server {
        budgets: Arc<SubjectBudgets>,
        addr: std::net::SocketAddr,
        gate: Arc<Gate>,
        dispatcher: Arc<PartitionDispatcher>,
        registry: Arc<ConnectionRegistry>,
        sync: Arc<SyncService>,
        sessions_built: Arc<CountsBuilds>,
        locks: Arc<LockRegistry>,
        topics: Arc<TopicRegistry>,
        counters: Arc<CounterRegistry>,
        journal: Arc<JournalStore>,
        queries: Arc<QueryRegistry>,
        searches: Arc<SearchRegistry>,
        /// The ids the registry's disconnect observers were called with.
        disconnects: Arc<parking_lot::Mutex<Vec<ConnectionId>>>,
        /// Owners of the lock registry while no connection is served. A
        /// connection's `AppState` is one more until `handle_socket` returns.
        idle_owners: usize,
    }

    impl Server {
        async fn start(config: ServerConfig) -> Self {
            Self::start_with(config, NetworkConfig::default(), None).await
        }

        /// [`Self::start`]; with `jwt_secret` the server verifies tokens.
        #[allow(clippy::too_many_lines)]
        async fn start_with(
            config: ServerConfig,
            network: NetworkConfig,
            jwt_secret: Option<String>,
        ) -> Self {
            let config = Arc::new(config);
            let gate = Arc::new(Gate {
                open: watch::channel(true).0,
                ended: AtomicUsize::new(0),
                served: AtomicUsize::new(0),
                takes: parking_lot::Mutex::default(),
                fault: parking_lot::Mutex::default(),
            });
            let registry = Arc::new(ConnectionRegistry::new());
            let disconnects = Arc::new(parking_lot::Mutex::new(Vec::new()));
            let seen = Arc::clone(&disconnects);
            registry.on_disconnect(Arc::new(move |id| seen.lock().push(id)));

            let factory = Arc::new(RecordStoreFactory::new(
                StorageConfig::default(),
                Arc::new(NullDataStore),
                Vec::new(),
            ));
            let queries = Arc::new(QueryRegistry::new());
            let sessions_built = Arc::new(CountsBuilds::default());
            let sync = Arc::new(
                SyncService::new(
                    Arc::new(crate::storage::merkle_sync::MerkleSyncManager::default()),
                    Arc::clone(&factory),
                    Arc::clone(&registry),
                    Arc::clone(&queries),
                )
                .with_durable_index(
                    Arc::clone(&sessions_built) as Arc<dyn DurableMerkleIndex + Send + Sync>,
                    Arc::new(NullDataStore),
                ),
            );
            let query = Arc::new(QueryService::new(
                Arc::clone(&queries),
                Arc::clone(&factory),
                Arc::clone(&registry),
                10_000,
                None,
                #[cfg(feature = "datafusion")]
                None,
            ));
            let (cluster, _changes) =
                ClusterState::new(Arc::new(ClusterConfig::default()), "close-test".to_string());
            let coordination = Arc::new(CoordinationService::new(
                Arc::new(cluster),
                Arc::clone(&registry),
            ));
            let messaging = Arc::new(MessagingService::new(Arc::clone(&registry)));
            let journal = Arc::new(JournalStore::new(16));
            let persistence = Arc::new(PersistenceService::with_journal_store(
                Arc::clone(&registry),
                "close-test".to_string(),
                Arc::clone(&journal),
            ));
            let searches = Arc::new(SearchRegistry::new());
            let search = Arc::new(SearchService::new(
                Arc::clone(&searches),
                Arc::new(HybridSearchRegistry::new()),
                Arc::new(parking_lot::RwLock::new(HashMap::new())),
                factory,
                Arc::clone(&registry),
                Arc::new(dashmap::DashMap::new()),
                Arc::new(IndexObserverFactory::new()),
            ));
            let locks = Arc::clone(coordination.lock_registry());
            let topics = messaging.topic_registry_arc();
            let counters = persistence.counter_registry_arc();

            macro_rules! gated {
                ($service:expr) => {
                    Gated {
                        service: Arc::clone(&$service),
                        gate: Arc::clone(&gate),
                    }
                };
            }
            let dispatcher = Arc::new(PartitionDispatcher::new(
                &DispatchConfig {
                    worker_count: 1,
                    channel_buffer_size: 64,
                },
                || {
                    let mut router = OperationRouter::new();
                    router.register(service_names::SYNC, gated!(sync));
                    router.register(service_names::QUERY, gated!(query));
                    router.register(service_names::COORDINATION, gated!(coordination));
                    router.register(service_names::MESSAGING, gated!(messaging));
                    router.register(service_names::PERSISTENCE, gated!(persistence));
                    router.register(service_names::SEARCH, gated!(search));
                    build_operation_pipeline(router, &config, None)
                },
            ));
            let hlc = HLC::new("close-test".to_string(), Box::new(SystemClock));
            // A token a second: what a test has spent is still spent when it
            // looks.
            let budgets = Arc::new(SubjectBudgets::new(1, BURST));
            let state = AppState {
                config: Arc::new(network),
                jwt_secret,
                op_budgets: Arc::clone(&budgets),
                registry: Arc::clone(&registry),
                operation_service: Some(Arc::new(OperationService::new(
                    Arc::new(parking_lot::Mutex::new(hlc)),
                    Arc::clone(&config),
                ))),
                dispatcher: Some(Arc::clone(&dispatcher)),
                lock_registry: Some(Arc::clone(&locks)),
                topic_registry: Some(Arc::clone(&topics)),
                counter_registry: Some(Arc::clone(&counters)),
                query_registry: Some(Arc::clone(&queries)),
                journal_store: Some(Arc::clone(&journal)),
                search_registry: Some(Arc::clone(&searches)),
                ..AppState::for_test()
            };
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            let addr = listener.local_addr().expect("local addr");
            let app = axum::Router::new()
                .route("/ws", axum::routing::get(ws_upgrade_handler))
                .with_state(state);
            tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            // Let the serve task start, so that its owners are counted.
            tokio::time::sleep(Duration::from_millis(50)).await;
            let idle_owners = Arc::strong_count(&locks);
            Self {
                budgets,
                addr,
                gate,
                dispatcher,
                registry,
                sync,
                sessions_built,
                locks,
                topics,
                counters,
                journal,
                queries,
                searches,
                disconnects,
                idle_owners,
            }
        }

        async fn connect(&self) -> (Client, ConnectionId) {
            let others = self.registry.count();
            let (client, _) = tokio_tungstenite::connect_async(format!("ws://{}/ws", self.addr))
                .await
                .expect("connect");
            until("the connection registers", || {
                self.registry.count() == others + 1
            })
            .await;
            let ids = self.registry.connections().into_iter().map(|conn| conn.id);
            (client, ids.max_by_key(|id| id.0).expect("registered"))
        }

        /// Spends the whole op budget of `conn`'s caller.
        async fn spend_budget(&self, conn: ConnectionId) {
            let handle = self.registry.get(conn).expect("connected");
            let principal = handle.metadata.read().await.principal.clone();
            let keys = CallerKeys::for_caller(principal.as_ref(), None);
            let budget = self.budgets.handle(&keys);
            while matches!(budget.charge(100), Charge::Allowed) {}
            while matches!(budget.charge(1), Charge::Allowed) {}
        }

        /// Fills what the server holds for a client that does not read: its
        /// socket and then its outbound queue.
        async fn fill_outbound(&self, conn: ConnectionId) {
            let handle = self.registry.get(conn).expect("connected");
            let filled = tokio::time::timeout(BOUND, async {
                let mut full = 0;
                while full < 20 {
                    if handle.try_send(OutboundMessage::Binary(vec![0; 1 << 20])) {
                        full = 0;
                    } else {
                        full += 1;
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                }
            });
            assert!(
                filled.await.is_ok(),
                "not within {BOUND:?}: the queue is full"
            );
        }

        /// Sends `messages` with the gate closed and returns once `enqueued` of
        /// them are in an inbox or in their handler.
        async fn hold(&self, client: &mut Client, messages: &[TopGunMessage], enqueued: usize) {
            self.gate.open.send_replace(false);
            let before = self.dispatcher.test_enqueue_log().len();
            for message in messages {
                send(client, message).await;
            }
            until("the requests are in flight", || {
                self.dispatcher.test_enqueue_log().len() == before + enqueued
            })
            .await;
        }

        /// Puts every dispatch permit of the only connection in use, sends one
        /// more frame, and returns once the read loop has read it. Reading it
        /// and waiting for a permit are one step on this runtime, because
        /// nothing is awaited in between.
        async fn wait_for_a_permit(&self, client: &mut Client) -> usize {
            const COST: u32 = 500;
            let requests: Vec<_> = (0..MAX_IN_FLIGHT)
                .map(|i| lock(&format!("late{i}")))
                .collect();
            self.hold(client, &requests, requests.len()).await;
            let item = rmp_serde::to_vec_named(&lock("dropped")).expect("encodes");
            let mut data = Vec::new();
            for _ in 0..COST {
                data.extend_from_slice(&u32::try_from(item.len()).expect("fits").to_be_bytes());
                data.extend_from_slice(&item);
            }
            send(
                client,
                &TopGunMessage::Batch(BatchMessage { count: COST, data }),
            )
            .await;

            // A charge of the whole budget is refused and takes nothing; the
            // wait it names is what has been spent.
            let handle = self.registry.connections().remove(0);
            let principal = handle.metadata.read().await.principal.clone();
            let budget = self
                .budgets
                .handle(&CallerKeys::for_caller(principal.as_ref(), None));
            until("the frame past the permits is read", || {
                matches!(budget.charge(BURST), Charge::Refused { retry_after }
                    if retry_after > Duration::from_secs(u64::from(COST) - 50))
            })
            .await;
            requests.len()
        }

        /// Opens the gate and waits until `requests` more handlers have ended.
        async fn let_run(&self, requests: usize) {
            let all = self.gate.ended.load(Ordering::SeqCst) + requests;
            self.gate.open.send_replace(true);
            until("every request ends", || {
                self.gate.ended.load(Ordering::SeqCst) == all
            })
            .await;
        }

        /// Waits until `handle_socket` has returned.
        async fn teardown_over(&self) {
            until("the teardown is over", || {
                Arc::strong_count(&self.locks) == self.idle_owners
            })
            .await;
        }

        /// The registries that still know `conn`.
        async fn left(&self, conn: ConnectionId) -> Vec<&'static str> {
            let mut left = Vec::new();
            let mut check = |name, holds: bool| {
                if holds {
                    left.push(name);
                }
            };
            check("connection", self.registry.get(conn).is_some());
            check("lock", self.locks.lock_count() > 0);
            check("topic", self.topics.subscribers("t").contains(&conn));
            check("counter", self.counters.subscribers("c").contains(&conn));
            check(
                "journal",
                self.journal.subscription_count_for_connection(conn) > 0,
            );
            check("query", self.queries.subscription_count() > 0);
            let receives = |map| self.queries.subscribers(map).connection_ids.contains(&conn);
            check("map follower", receives("m"));
            check("OR-Map follower", receives("o"));
            check(
                "search",
                !self.searches.get_subscriptions_for_map("m").is_empty(),
            );
            let mut ctx = OperationContext::new(
                0,
                service_names::SYNC,
                Timestamp {
                    millis: 1,
                    counter: 0,
                    node_id: "close-test".to_string(),
                },
                30_000,
            );
            ctx.connection_id = Some(conn);
            let built = self.sessions_built.0.load(Ordering::SeqCst);
            Arc::clone(&self.sync)
                .oneshot(Operation::MerkleReqBucket {
                    ctx,
                    payload: MerkleReqBucketMessage {
                        payload: MerkleReqBucketPayload {
                            map_name: "m".to_string(),
                            path: String::new(),
                        },
                    },
                })
                .await
                .expect("the bucket request is served");
            check(
                "sync session",
                self.sessions_built.0.load(Ordering::SeqCst) == built,
            );
            left
        }

        /// Waits until `held`'s lock can be taken by another connection.
        async fn lock_is_free(&self, name: &str) {
            until("another client gets the lock", || {
                matches!(
                    self.locks.try_acquire(name, ConnectionId(9_999), None),
                    Ok(LockOutcome::Granted { .. })
                )
            })
            .await;
            self.locks.release_on_disconnect(ConnectionId(9_999));
        }
    }

    /// Waits until `holds`, and fails naming `what` after [`BOUND`].
    async fn until(what: &str, mut holds: impl FnMut() -> bool) {
        let held = tokio::time::timeout(BOUND, async {
            while !holds() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        assert!(held.is_ok(), "not within {BOUND:?}: {what}");
    }

    async fn send(client: &mut Client, message: &TopGunMessage) {
        let frame = rmp_serde::to_vec_named(message).expect("encodes");
        tokio::time::timeout(BOUND, client.send(Message::Binary(frame.into())))
            .await
            .expect("sent in time")
            .expect("send");
    }

    fn lock(name: &str) -> TopGunMessage {
        TopGunMessage::LockRequest {
            payload: LockRequestPayload {
                request_id: name.to_string(),
                name: name.to_string(),
                ttl: None,
            },
        }
    }

    /// The admission with a token that expires in `secs`.
    fn auth(secs: u64) -> TopGunMessage {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("after the epoch");
        let token = jsonwebtoken::encode(
            &jsonwebtoken::Header::default(),
            &serde_json::json!({ "sub": "user", "exp": now.as_secs() + secs }),
            &jsonwebtoken::EncodingKey::from_secret(SECRET.as_bytes()),
        )
        .expect("token");
        TopGunMessage::Auth(AuthMessage {
            token,
            protocol_version: None,
            device_token: None,
        })
    }

    fn sync_init() -> TopGunMessage {
        TopGunMessage::SyncInit(SyncInitMessage {
            map_name: "m".to_string(),
            last_sync_timestamp: None,
        })
    }

    fn or_sync_init() -> TopGunMessage {
        TopGunMessage::ORMapSyncInit(ORMapSyncInit {
            map_name: "o".to_string(),
            root_hash: 0,
            bucket_hashes: HashMap::new(),
            last_sync_timestamp: None,
            claimed_epoch: None,
        })
    }

    /// One request per registry a request enters its connection into. A sync
    /// init enters it as a follower of its map beside the session, so both kinds
    /// are here.
    fn one_of_each() -> Vec<TopGunMessage> {
        vec![
            sync_init(),
            or_sync_init(),
            lock("late"),
            TopGunMessage::TopicSub {
                payload: TopicSubPayload {
                    topic: "t".to_string(),
                },
            },
            TopGunMessage::CounterRequest {
                payload: CounterRequestPayload {
                    name: "c".to_string(),
                },
            },
            TopGunMessage::JournalSubscribe(JournalSubscribeData {
                request_id: "j".to_string(),
                from_sequence: None,
                map_name: None,
                types: None,
            }),
            TopGunMessage::SearchSub {
                payload: SearchSubPayload {
                    subscription_id: "s".to_string(),
                    map_name: "m".to_string(),
                    query: "word".to_string(),
                    options: None,
                },
            },
            TopGunMessage::QuerySub(QuerySubMessage {
                payload: QuerySubPayload {
                    query_id: "q".to_string(),
                    map_name: "m".to_string(),
                    query: Query::default(),
                    fields: None,
                    snapshot_only: false,
                },
            }),
        ]
    }

    /// Takes the lock `held` for the client, so that a test sees when the
    /// teardown releases what the connection holds.
    async fn take_lock(server: &Server, client: &mut Client, conn: ConnectionId) {
        send(client, &lock("held")).await;
        until("the client holds its lock", || {
            server.locks.holder("held") == Some(conn)
        })
        .await;
    }

    /// Ends a connection with `end` while one request per registry is in
    /// flight: its lock is free before any of them ends, and once they have
    /// ended and the teardown is over no registry knows the connection.
    async fn ends_with_requests_in_flight<F: std::future::Future<Output = Option<Client>>>(
        end: impl FnOnce(Client, Arc<ConnectionRegistry>) -> F,
    ) {
        let server = Server::start(ServerConfig::default()).await;
        let (mut client, conn) = server.connect().await;
        take_lock(&server, &mut client, conn).await;
        let requests = one_of_each();
        server.hold(&mut client, &requests, requests.len()).await;

        let _client = end(client, Arc::clone(&server.registry)).await;
        server.lock_is_free("held").await;
        assert_eq!(server.gate.served.load(Ordering::SeqCst), 1, "all held");

        server.let_run(requests.len()).await;
        server.teardown_over().await;
        assert_eq!(server.left(conn).await, Vec::<&str>::new());
    }

    /// TG-WS-005, a close frame of the client.
    #[tokio::test]
    async fn nothing_is_left_of_a_closed_connection_with_requests_in_flight() {
        ends_with_requests_in_flight(|mut client, _| async move {
            client.send(Message::Close(None)).await.expect("close");
            Some(client)
        })
        .await;
    }

    /// TG-WS-005, a cancelled connection: the reaper, a lost owed event, a
    /// device takeover and an ended writer all end it so.
    #[tokio::test]
    async fn nothing_is_left_of_a_cancelled_connection_with_requests_in_flight() {
        ends_with_requests_in_flight(|client, registry| async move {
            registry.connections()[0].cancel();
            Some(client)
        })
        .await;
    }

    /// TG-WS-005, a socket that ends without a close frame.
    #[tokio::test]
    async fn nothing_is_left_of_a_dropped_connection_with_requests_in_flight() {
        ends_with_requests_in_flight(|client, _| async move {
            drop(client);
            None
        })
        .await;
    }

    /// TG-WS-005, the server's own shutdown, which takes the connection out of
    /// the registry before its teardown begins.
    #[tokio::test]
    async fn nothing_is_left_of_a_drained_connection_with_requests_in_flight() {
        ends_with_requests_in_flight(|client, registry| async move {
            for handle in registry.drain_all() {
                assert!(handle.try_send(OutboundMessage::Close(None)));
            }
            Some(client)
        })
        .await;
    }

    /// TG-WS-005, TG-SYNC-006: a sync init whose handler runs only after its
    /// connection was released enters a follower that the second release takes
    /// out. Left in, every later write of the map would go through a lane for
    /// nobody.
    #[tokio::test]
    async fn a_sync_init_in_flight_when_its_connection_ends_leaves_no_follower() {
        for is_closed in [false, true] {
            let server = Server::start(ServerConfig::default()).await;
            let (mut client, conn) = server.connect().await;
            server
                .hold(&mut client, &[sync_init(), or_sync_init()], 2)
                .await;
            if is_closed {
                client.send(Message::Close(None)).await.expect("close");
            } else {
                server.registry.connections()[0].cancel();
            }
            until("the connection is released", || {
                server.registry.get(conn).is_none()
            })
            .await;
            assert_eq!(server.gate.served.load(Ordering::SeqCst), 0, "both held");

            server.let_run(2).await;
            server.teardown_over().await;
            assert_eq!(server.gate.served.load(Ordering::SeqCst), 2, "both ran");
            for map in ["m", "o"] {
                let receivers = server.queries.subscribers(map);
                assert!(
                    receivers.connection_ids.is_empty(),
                    "closed {is_closed}, {map}: {:?}",
                    receivers.connection_ids
                );
            }
        }
    }

    /// TG-WS-005, an envelope: its messages are handed on one after another, so
    /// all but the first reach a worker only after the first release.
    #[tokio::test]
    async fn nothing_is_left_of_a_cancelled_connection_with_an_envelope_in_flight() {
        let server = Server::start(ServerConfig::default()).await;
        let (mut client, conn) = server.connect().await;
        take_lock(&server, &mut client, conn).await;
        // A `QUERY_SUB` waits for a subscribe slot and a sync request for a
        // turn, which a cancelled connection does not get, and that ends its
        // envelope. The first sync init has its turn before the cancel.
        let mut requests = one_of_each();
        requests.retain(|request| {
            !matches!(
                request,
                TopGunMessage::QuerySub(_) | TopGunMessage::ORMapSyncInit(_)
            )
        });
        let mut data = Vec::new();
        for request in &requests {
            let item = rmp_serde::to_vec_named(request).expect("encodes");
            data.extend_from_slice(&u32::try_from(item.len()).expect("fits").to_be_bytes());
            data.extend_from_slice(&item);
        }
        let envelope = TopGunMessage::Batch(BatchMessage {
            count: u32::try_from(requests.len()).expect("fits"),
            data,
        });
        server.hold(&mut client, &[envelope], 1).await;

        // Cancelled, not closed: the read loop reads no close frame before the
        // envelope's search subscribe has been handed on.
        server.registry.connections()[0].cancel();
        server.lock_is_free("held").await;
        server.let_run(requests.len()).await;
        server.teardown_over().await;
        assert_eq!(server.left(conn).await, Vec::<&str>::new());
    }

    /// TG-WS-005: the release waits for no request, also when the connection
    /// has every dispatch permit in use, and the client's socket ends with it.
    #[tokio::test]
    async fn a_lock_is_released_while_every_request_slot_is_in_use() {
        let server = Server::start(ServerConfig::default()).await;
        let (mut client, conn) = server.connect().await;
        take_lock(&server, &mut client, conn).await;
        let requests: Vec<_> = (0..MAX_IN_FLIGHT)
            .map(|i| lock(&format!("late{i}")))
            .collect();
        server.hold(&mut client, &requests, requests.len()).await;

        server.registry.connections()[0].cancel();
        server.lock_is_free("held").await;
        tokio::time::timeout(BOUND, async {
            while let Some(Ok(_)) = client.next().await {}
        })
        .await
        .expect("the client's socket ends while the requests are in flight");
        assert_eq!(server.gate.served.load(Ordering::SeqCst), 1, "all held");

        server.let_run(requests.len()).await;
        server.teardown_over().await;
        assert_eq!(server.left(conn).await, Vec::<&str>::new());
    }

    /// TG-WS-005 (a): a read loop that waits for a permit sees the cancel.
    #[tokio::test]
    async fn a_connection_cancelled_while_it_waits_for_a_permit_releases_its_lock() {
        let server = Server::start(ServerConfig::default()).await;
        let (mut client, conn) = server.connect().await;
        take_lock(&server, &mut client, conn).await;
        let held = server.wait_for_a_permit(&mut client).await;

        server.registry.connections()[0].cancel();
        server.lock_is_free("held").await;
        assert_eq!(server.gate.served.load(Ordering::SeqCst), 1, "all held");

        server.let_run(held).await;
        server.teardown_over().await;
        assert_eq!(server.left(conn).await, Vec::<&str>::new());
        assert_eq!(
            server.gate.served.load(Ordering::SeqCst),
            1 + held,
            "the frame that got no permit is dropped"
        );
    }

    /// TG-AUTH-001: a read loop that waits for a permit sees the token expire.
    #[tokio::test]
    async fn a_token_that_expires_while_its_connection_waits_for_a_permit_closes_it() {
        let network = NetworkConfig {
            jwt_clock_skew_secs: 0,
            ..NetworkConfig::default()
        };
        let server =
            Server::start_with(ServerConfig::default(), network, Some(SECRET.to_string())).await;
        let (mut client, conn) = server.connect().await;
        send(&mut client, &auth(10)).await;
        take_lock(&server, &mut client, conn).await;
        let held = server.wait_for_a_permit(&mut client).await;

        let refused = tokio::time::timeout(BOUND * 2, async {
            let mut code = None;
            while let Some(Ok(frame)) = client.next().await {
                if let Message::Binary(bytes) = frame {
                    if let Ok(TopGunMessage::AuthFail(fail)) = rmp_serde::from_slice(&bytes) {
                        code = fail.code;
                    }
                }
            }
            code
        })
        .await
        .expect("the client's socket ends while the requests are in flight");
        assert_eq!(refused, Some(AUTH_FAIL_TOKEN_EXPIRED));
        server.lock_is_free("held").await;
        assert_eq!(server.gate.served.load(Ordering::SeqCst), 1, "all held");

        server.let_run(held).await;
        server.teardown_over().await;
        assert_eq!(server.left(conn).await, Vec::<&str>::new());
    }

    /// TG-WS-005: a lock that went to another client between the two releases
    /// stays with it, although a request of the ended connection asked for it
    /// too, and so do that client's subscriptions.
    #[tokio::test]
    async fn the_second_release_leaves_another_owner_alone() {
        let server = Server::start(ServerConfig::default()).await;
        let (mut client, conn) = server.connect().await;
        take_lock(&server, &mut client, conn).await;
        let other = ConnectionId(9_998);
        server.topics.subscribe("t", other).expect("subscribes");
        server.counters.subscribe("c", other);
        let mut requests = one_of_each();
        requests.extend([lock("held"), lock("late2"), lock("late3")]);
        server.hold(&mut client, &requests, requests.len()).await;

        client.send(Message::Close(None)).await.expect("close");
        until("the other client gets the lock", || {
            matches!(
                server.locks.try_acquire("held", other, None),
                Ok(LockOutcome::Granted { .. })
            )
        })
        .await;
        let token = server.locks.current_token("held");
        server.let_run(requests.len()).await;
        server.teardown_over().await;

        assert_eq!(*server.disconnects.lock(), vec![conn, conn], "two releases");
        assert_eq!(server.locks.holder("held"), Some(other));
        assert_eq!(server.locks.current_token("held"), token);
        assert_eq!(server.locks.lock_count(), 1, "the late ones are gone");
        assert_eq!(server.topics.subscribers("t"), vec![other]);
        assert_eq!(server.counters.subscribers("c"), vec![other]);
        assert_eq!(server.left(conn).await, vec!["lock"], "only the other's");
    }

    /// TG-WS-005 (b): a request the operation timeout ended frees its permit,
    /// which ends the wait, and its handler is gone by then: it enters nothing
    /// afterwards.
    #[tokio::test]
    async fn a_timed_out_request_ends_the_wait_and_never_runs_on() {
        // Longer than the 2 s the teardown waits for the writer, so that the
        // first release finds the requests still in flight.
        let server = Server::start(ServerConfig {
            default_operation_timeout_ms: 3_500,
            ..ServerConfig::default()
        })
        .await;
        let (mut client, conn) = server.connect().await;
        take_lock(&server, &mut client, conn).await;
        server
            .hold(&mut client, &[sync_init(), lock("late")], 2)
            .await;
        client.send(Message::Close(None)).await.expect("close");

        server.teardown_over().await;
        assert_eq!(*server.disconnects.lock(), vec![conn, conn], "two releases");
        assert_eq!(server.gate.ended.load(Ordering::SeqCst), 3, "all ended");
        server.gate.open.send_replace(true);
        assert_eq!(server.left(conn).await, Vec::<&str>::new());
        assert_eq!(server.gate.served.load(Ordering::SeqCst), 1);
    }

    /// The second release is paid only by a connection that had requests in
    /// flight.
    #[tokio::test]
    async fn an_idle_connection_is_released_once() {
        let server = Server::start(ServerConfig::default()).await;
        let (mut client, conn) = server.connect().await;
        take_lock(&server, &mut client, conn).await;
        client.send(Message::Close(None)).await.expect("close");
        server.lock_is_free("held").await;
        server.teardown_over().await;
        assert_eq!(*server.disconnects.lock(), vec![conn]);
        assert_eq!(server.left(conn).await, Vec::<&str>::new());
    }
    // -- Every sync request is served or named (TG-SYNC-006) --

    /// The four requests of a map's walk, each with the `details` that name it.
    fn walk_requests() -> Vec<(TopGunMessage, rmpv::Value)> {
        let named = |kind: &str, map: &str, path: Option<&str>| {
            let mut details = vec![("type".into(), kind.into()), ("mapName".into(), map.into())];
            details.extend(path.map(|path| ("path".into(), path.into())));
            rmpv::Value::Map(details)
        };
        let (map_name, path) = ("m".to_string(), "a1".to_string());
        let or_bucket = TopGunMessage::ORMapMerkleReqBucket(ORMapMerkleReqBucket {
            payload: ORMapMerkleReqBucketPayload {
                map_name: map_name.clone(),
                path: path.clone(),
            },
        });
        let bucket = TopGunMessage::MerkleReqBucket(MerkleReqBucketMessage {
            payload: MerkleReqBucketPayload { map_name, path },
        });
        vec![
            (sync_init(), named("SYNC_INIT", "m", None)),
            (or_sync_init(), named("ORMAP_SYNC_INIT", "o", None)),
            (bucket, named("MERKLE_REQ_BUCKET", "m", Some("a1"))),
            (or_bucket, named("ORMAP_MERKLE_REQ_BUCKET", "m", Some("a1"))),
        ]
    }

    /// The next frame `client` can read for which `pick` has something. Fails
    /// naming `what` after [`BOUND`].
    async fn read_until<T>(
        client: &mut Client,
        what: &str,
        pick: impl Fn(TopGunMessage) -> Option<T>,
    ) -> T {
        let picked = tokio::time::timeout(BOUND, async {
            loop {
                let frame = client.next().await.expect("the socket is open");
                let Message::Binary(bytes) = frame.expect("a frame") else {
                    continue;
                };
                // What `fill_outbound` sends is no message.
                if let Some(picked) = rmp_serde::from_slice(&bytes).ok().and_then(&pick) {
                    return picked;
                }
            }
        })
        .await;
        picked.unwrap_or_else(|_| panic!("not within {BOUND:?}: {what}"))
    }

    fn error_of(message: TopGunMessage) -> Option<ErrorPayload> {
        match message {
            TopGunMessage::Error { payload } => Some(payload),
            _ => None,
        }
    }

    /// An answer whose encoding fails.
    fn unencodable() -> OperationResponse {
        OperationResponse::Message(Box::new(TopGunMessage::Error {
            payload: ErrorPayload {
                code: 0,
                message: UNENCODABLE.to_string(),
                details: None,
            },
        }))
    }

    /// A walk request that fails is answered with an `ERROR` that names it, so
    /// the client can send it again: on a timeout, a store error, a denied map,
    /// a refusal of the worker and an answer that cannot be encoded.
    #[tokio::test]
    async fn every_failed_sync_request_is_named() {
        let faults: [(&str, u32, Option<Fault>); 5] = [
            ("timeout", 504, None),
            (
                "store error",
                500,
                Some(|| Err(OperationError::Internal(anyhow::anyhow!("a secret path")))),
            ),
            (
                "denied",
                403,
                Some(|| {
                    Err(OperationError::Forbidden {
                        map_name: "m".to_string(),
                    })
                }),
            ),
            ("overloaded", 429, Some(|| Err(OperationError::Overloaded))),
            ("unencodable", 500, Some(|| Ok(unencodable()))),
        ];
        for (case, code, fault) in faults {
            let server = Server::start(ServerConfig {
                default_operation_timeout_ms: 300,
                ..ServerConfig::default()
            })
            .await;
            let (mut client, _) = server.connect().await;
            server.gate.open.send_replace(fault.is_some());
            *server.gate.fault.lock() = fault;
            for (request, name) in walk_requests() {
                send(&mut client, &request).await;
                let what = format!("the error of {name} on {case}");
                let error = read_until(&mut client, &what, error_of).await;
                assert_eq!(error.code, code, "{case}, {name}");
                assert_eq!(error.details, Some(name), "{case}");
                assert!(!error.message.contains("secret"), "{}", error.message);
            }
        }
    }

    /// A walk request the op budget refuses is named too.
    #[tokio::test]
    async fn a_sync_request_over_the_op_budget_is_named() {
        let server = Server::start(ServerConfig::default()).await;
        let (mut client, conn) = server.connect().await;
        for (request, name) in walk_requests() {
            server.spend_budget(conn).await;
            send(&mut client, &request).await;
            let error = read_until(&mut client, "the budget's refusal", error_of).await;
            assert_eq!((error.code, error.details), (429, Some(name)));
        }
    }

    /// The named refusal of the op budget waits for a place in a full outbound
    /// queue: dropped, the client would wait for its answer for ever.
    #[tokio::test]
    async fn a_named_refusal_waits_for_a_place_in_a_full_queue() {
        let server = Server::start_with(ServerConfig::default(), short_queue(), None).await;
        let (mut client, conn) = server.connect().await;
        server.fill_outbound(conn).await;
        server.spend_budget(conn).await;
        let (request, name) = walk_requests().remove(2);
        send(&mut client, &request).await;
        // Long enough for the read loop to have met the full queue.
        tokio::time::sleep(Duration::from_millis(300)).await;

        let error = read_until(&mut client, "the named refusal", error_of).await;
        assert_eq!((error.code, error.details), (429, Some(name)));
    }

    /// The wait above ends with the connection: at its cancel, and at the
    /// expiry of its token, which nothing else watches meanwhile.
    #[tokio::test]
    async fn a_named_refusal_that_finds_no_place_ends_with_the_connection() {
        for is_cancelled in [true, false] {
            let server =
                Server::start_with(ServerConfig::default(), short_queue(), Some(SECRET.into()))
                    .await;
            let (mut client, conn) = server.connect().await;
            let lives = if is_cancelled { 3_600 } else { 4 };
            send(&mut client, &auth(lives)).await;
            take_lock(&server, &mut client, conn).await;
            server.fill_outbound(conn).await;
            server.spend_budget(conn).await;
            send(&mut client, &sync_init()).await;
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!(server.registry.count(), 1, "the client only does not read");

            if is_cancelled {
                server.registry.connections()[0].cancel();
            }
            server.lock_is_free("held").await;
            server.teardown_over().await;
        }
    }

    /// An outbound queue a test can fill, and tokens with no leeway.
    fn short_queue() -> NetworkConfig {
        let mut network = NetworkConfig {
            jwt_clock_skew_secs: 0,
            ..NetworkConfig::default()
        };
        network.connection.outbound_channel_capacity = 4;
        network
    }

    /// More walk requests than the global inbox holds are all served, and a
    /// request of another client still finds room in it.
    #[tokio::test]
    async fn a_storm_of_sync_requests_refuses_nobody() {
        let server = Server::start(ServerConfig::default()).await;
        server.gate.open.send_replace(false);
        let mut clients = Vec::new();
        for _ in 0..4 {
            let (mut client, _) = server.connect().await;
            for _ in 0..MAX_IN_FLIGHT {
                send(&mut client, &sync_init()).await;
            }
            clients.push(client);
        }
        // Long enough for every request to be in the inbox or waiting.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let (mut other, _) = server.connect().await;
        send(&mut other, &lock("other")).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        let in_inbox = server.dispatcher.test_enqueue_log().len();
        server.gate.open.send_replace(true);

        let answer = |message| match message {
            TopGunMessage::SyncRespRoot(_) | TopGunMessage::LockGranted { .. } => Some(None),
            other => error_of(other).map(|error| Some(error.code)),
        };
        let refused = read_until(&mut other, "the other client's answer", answer).await;
        assert_eq!(refused, None, "the other client is served");
        for client in &mut clients {
            for _ in 0..MAX_IN_FLIGHT {
                let refused = read_until(client, "a root", answer).await;
                assert_eq!(refused, None, "every walk request is served");
            }
        }
        assert_eq!(in_inbox, 9, "eight turns and the other client's request");
    }

    /// A wait for a turn ends with its connection, and its request never runs.
    #[tokio::test]
    async fn a_wait_for_a_turn_ends_with_the_connection() {
        let server = Server::start(ServerConfig::default()).await;
        let (mut client, conn) = server.connect().await;
        server.hold(&mut client, &vec![sync_init(); 20], 8).await;
        tokio::time::sleep(Duration::from_millis(100)).await;

        server.registry.connections()[0].cancel();
        until("the connection is released", || {
            server.registry.get(conn).is_none()
        })
        .await;
        server.let_run(8).await;
        server.teardown_over().await;
        assert_eq!(
            server.dispatcher.test_enqueue_log().len(),
            8,
            "no request of a dead connection takes a turn"
        );
    }

    /// Two clients whose own sync requests keep their `PING` unread for more
    /// than twice the idle limit are not reaped: each gets a turn well within
    /// it, and a turn is as good a sign of life as the `PING`.
    #[tokio::test]
    async fn a_turn_counts_as_a_sign_of_life() {
        const IDLE: Duration = Duration::from_secs(2);
        let server = Server::start(ServerConfig::default()).await;
        *server.gate.takes.lock() = Duration::from_millis(50);
        let (mut one, _) = server.connect().await;
        let (mut two, _) = server.connect().await;
        let begun = std::time::Instant::now();
        for _ in 0..95 {
            send(&mut one, &sync_init()).await;
            send(&mut two, &sync_init()).await;
        }
        let ping = TopGunMessage::Ping(topgun_core::messages::PingData { timestamp: 1 });
        send(&mut one, &ping).await;
        send(&mut two, &ping).await;

        let pings = || {
            let log = server.dispatcher.test_enqueue_log();
            log.iter().filter(|op| op.kind == EnqueueKind::Ping).count()
        };
        let read = tokio::time::timeout(BOUND * 2, async {
            while pings() < 2 {
                let reaped =
                    crate::network::reaper::reap_stale_once(&server.registry, IDLE, BOUND).await;
                assert_eq!(reaped, 0, "a client that is served is reaped");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        });
        assert!(read.await.is_ok(), "not in time: both PINGs are read");
        assert!(begun.elapsed() > IDLE * 5 / 2, "fixture: they waited");
    }

    /// A client that does not read its answers holds no turn: with more of them
    /// stuck than there are turns, another client's walk goes on.
    #[tokio::test]
    async fn a_client_that_does_not_read_holds_no_turn() {
        let server = Server::start_with(ServerConfig::default(), short_queue(), None).await;
        let (mut slow, slow_conn) = server.connect().await;
        server.fill_outbound(slow_conn).await;
        for _ in 0..20 {
            send(&mut slow, &sync_init()).await;
        }
        until("the worker has answered the slow client", || {
            server.gate.served.load(Ordering::SeqCst) >= 8
        })
        .await;

        let (mut other, _) = server.connect().await;
        send(&mut other, &sync_init()).await;
        let is_root = |message| matches!(message, TopGunMessage::SyncRespRoot(_)).then_some(());
        read_until(&mut other, "the other client's root", is_root).await;
    }
}
