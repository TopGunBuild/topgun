//! Integration test: the WebSocket read loop charges each frame, and `/sync`
//! each request, to the budget every connection and request of one caller
//! shares (TG-RATE-002).
//!
//! The budget table is reachable only through the read loop and the `/sync`
//! handler, so every test here boots both behind axum, served with connect info
//! as the shipped binary is, connects real clients and observes the wire. No
//! dispatcher is wired: a frame the budget admits is dropped silently and a
//! request it admits is answered 200, so the 429s a client receives are the
//! whole observation.
//!
//! Every server here refills one token per second up to a burst of 100, so an
//! `OP_BATCH` of 60 fits a full budget once and the second one is refused.
//! Frames of two connections are ordered by reading the first until it has
//! been quiet for a while before the second sends: the first frame has been
//! charged by then. A late frame can only lower a 429 count; every assertion
//! that a 429 arrives turns red on a lost frame rather than green.

use std::net::SocketAddr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use topgun_core::messages::{
    AuthMessage, ClientOp, HttpSyncRequest, Message, OpBatchMessage, OpBatchPayload,
};
use topgun_server::network::config::{ConnectionConfig, NetworkConfig};
use topgun_server::network::handlers::AppState;

const SECRET: &str = "subject-budget-test-secret";
const TENANT_CLAIM: &str = "org";
const GUEST_CLAIM: &str = "guest";

/// Upper bound on any single wait for an observation. Its expiry fails the
/// test: nothing is concluded from a wait that ran out.
const GUARD: Duration = Duration::from_secs(10);

/// How long a connection must stay silent before the test takes what it
/// received as complete.
const QUIET: Duration = Duration::from_secs(1);

type Client =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

struct Booted {
    port: u16,
    _shutdown_tx: tokio::sync::oneshot::Sender<()>,
}

/// Boots the upgrade and `/sync` handlers with a budget of 100 refilled at 1
/// per second, served with connect info. `jwt` turns token verification on,
/// with tenancy and the guest claim; without it the server is `NO_AUTH`.
/// `trust_forwarded_for` is the trusted-proxy setting.
async fn boot_with(jwt: bool, trust_forwarded_for: bool) -> Booted {
    let config = NetworkConfig {
        connection: ConnectionConfig {
            data_plane_max_ops_per_sec: 1,
            data_plane_ops_burst: 100,
            ..ConnectionConfig::default()
        },
        tenant_claim: jwt.then(|| TENANT_CLAIM.to_string()),
        guest_claim: jwt.then(|| GUEST_CLAIM.to_string()),
        trust_forwarded_for,
        ..NetworkConfig::default()
    };
    let state = AppState {
        op_budgets: AppState::op_budgets_for(&config),
        config: std::sync::Arc::new(config),
        jwt_secret: jwt.then(|| SECRET.to_string()),
        ..AppState::for_test()
    };

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind should succeed");
    let port = listener.local_addr().expect("local_addr").port();
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let app = axum::Router::new()
        .route(
            "/ws",
            axum::routing::get(topgun_server::network::handlers::ws_upgrade_handler),
        )
        .route(
            "/sync",
            axum::routing::post(topgun_server::network::handlers::http_sync_handler),
        )
        .with_state(state);
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            let _ = shutdown_rx.await;
        })
        .await
        .expect("serve should not fail");
    });

    Booted {
        port,
        _shutdown_tx: shutdown_tx,
    }
}

async fn boot(jwt: bool) -> Booted {
    boot_with(jwt, false).await
}

/// A token for `sub`, with the tenant claim when `tenant` is set and the guest
/// claim when `guest`.
fn token(sub: &str, tenant: Option<&str>, guest: bool) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock after epoch")
        .as_secs();
    let mut claims = json!({ "sub": sub, "exp": now + 3600 });
    if let Some(tenant) = tenant {
        claims[TENANT_CLAIM] = Value::from(tenant);
    }
    if guest {
        claims[GUEST_CLAIM] = Value::from(true);
    }
    jsonwebtoken::encode(
        &jsonwebtoken::Header::default(),
        &claims,
        &jsonwebtoken::EncodingKey::from_secret(SECRET.as_bytes()),
    )
    .expect("token encodes")
}

async fn connect(port: u16) -> Client {
    connect_forwarded(port, None).await
}

/// A connection whose upgrade request carries `X-Forwarded-For: xff` when set.
async fn connect_forwarded(port: u16, xff: Option<&str>) -> Client {
    let mut request = format!("ws://127.0.0.1:{port}/ws")
        .into_client_request()
        .expect("a valid request");
    if let Some(xff) = xff {
        request
            .headers_mut()
            .insert("x-forwarded-for", xff.parse().expect("a valid header"));
    }
    let (ws, _) = connect_async(request)
        .await
        .expect("WebSocket connect should succeed");
    ws
}

async fn send(ws: &mut Client, msg: &Message) {
    let bytes = rmp_serde::to_vec_named(msg).expect("message serializes");
    ws.send(WsMessage::Binary(bytes.into()))
        .await
        .expect("frame is sent");
}

fn auth(token: &str) -> Message {
    Message::Auth(AuthMessage {
        token: token.to_string(),
        protocol_version: None,
        device_token: None,
    })
}

/// Reads frames until one satisfies `want`, which is returned.
async fn read_until(ws: &mut Client, what: &str, want: impl Fn(&Message) -> bool) -> Message {
    loop {
        let frame = tokio::time::timeout(GUARD, ws.next())
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
            .unwrap_or_else(|| panic!("the stream ended before {what}"))
            .expect("the stream is healthy");
        if let WsMessage::Binary(bytes) = frame {
            if let Ok(msg) = rmp_serde::from_slice::<Message>(&bytes) {
                if want(&msg) {
                    return msg;
                }
            }
        }
    }
}

/// A connection that has completed the handshake with `token`.
async fn authed(port: u16, token: &str) -> Client {
    let mut ws = connect(port).await;
    send(&mut ws, &auth(token)).await;
    read_until(&mut ws, "AUTH_ACK", |m| matches!(m, Message::AuthAck(_))).await;
    ws
}

/// Every message received until the connection has been silent for [`QUIET`].
async fn quiet(ws: &mut Client) -> Vec<Message> {
    let mut seen = Vec::new();
    while let Ok(next) = tokio::time::timeout(QUIET, ws.next()).await {
        match next {
            None | Some(Err(_)) => panic!("the connection closed; received {seen:?}"),
            Some(Ok(WsMessage::Binary(bytes))) => {
                if let Ok(msg) = rmp_serde::from_slice::<Message>(&bytes) {
                    seen.push(msg);
                }
            }
            Some(Ok(_)) => {}
        }
    }
    seen
}

fn rate_limited(seen: &[Message]) -> usize {
    seen.iter()
        .filter(|m| matches!(m, Message::Error { payload } if payload.code == 429))
        .count()
}

fn op_batch(n: usize) -> Message {
    Message::OpBatch(OpBatchMessage {
        payload: OpBatchPayload {
            ops: vec![ClientOp::default(); n],
            ..Default::default()
        },
    })
}

/// Sends `OP_BATCH(n)` and returns how many 429s the connection received
/// before it went quiet.
async fn batch_429s(ws: &mut Client, n: usize) -> usize {
    send(ws, &op_batch(n)).await;
    rate_limited(&quiet(ws).await)
}

/// `POST /sync` of `n` operations, with a bearer token and an
/// `X-Forwarded-For` header when set.
async fn post_sync(
    port: u16,
    n: usize,
    bearer: Option<&str>,
    xff: Option<&str>,
) -> reqwest::Response {
    let body = rmp_serde::to_vec_named(&HttpSyncRequest {
        client_id: "sync-client".to_string(),
        operations: Some(vec![ClientOp::default(); n]),
        ..HttpSyncRequest::default()
    })
    .expect("request serializes");
    let mut request = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}/sync"))
        .body(body);
    if let Some(token) = bearer {
        request = request.bearer_auth(token);
    }
    if let Some(xff) = xff {
        request = request.header("x-forwarded-for", xff);
    }
    tokio::time::timeout(GUARD, request.send())
        .await
        .expect("the answer arrives in time")
        .expect("the request is answered")
}

/// The status of [`post_sync`].
async fn sync_status(port: u16, n: usize, bearer: Option<&str>, xff: Option<&str>) -> u16 {
    post_sync(port, n, bearer, xff).await.status().as_u16()
}

#[tokio::test]
async fn two_connections_of_one_principal_share_one_budget() {
    let server = boot(true).await;
    let alice = token("alice", Some("a"), false);
    let mut a = authed(server.port, &alice).await;
    let mut b = authed(server.port, &alice).await;
    assert_eq!(batch_429s(&mut a, 60).await, 0);
    assert_eq!(
        batch_429s(&mut b, 60).await,
        1,
        "the second connection draws on the budget the first spent"
    );

    // Control: the same with the second connection under another `sub`.
    let server = boot(true).await;
    let mut a = authed(server.port, &alice).await;
    let mut b = authed(server.port, &token("bob", Some("a"), false)).await;
    assert_eq!(batch_429s(&mut a, 60).await, 0);
    assert_eq!(batch_429s(&mut b, 60).await, 0);
}

#[tokio::test]
async fn tenant_and_kind_split_the_budget() {
    let server = boot(true).await;
    for (tenant, guest) in [("a", false), ("b", false), ("a", true)] {
        let mut ws = authed(server.port, &token("same-sub", Some(tenant), guest)).await;
        assert_eq!(
            batch_429s(&mut ws, 60).await,
            0,
            "tenant {tenant}, guest {guest}: a budget of its own"
        );
    }
}

#[tokio::test]
async fn guests_of_one_address_share_one_guest_budget() {
    let server = boot(true).await;
    let mut first = authed(server.port, &token("visitor-1", Some("a"), true)).await;
    let mut second = authed(server.port, &token("visitor-2", Some("a"), true)).await;
    assert_eq!(batch_429s(&mut first, 60).await, 0);
    assert_eq!(
        batch_429s(&mut second, 60).await,
        1,
        "a fresh guest `sub` from the same address gets no fresh budget"
    );

    // Control: a guest of another tenant and a user of the same tenant, from
    // the same address, draw on budgets of their own.
    let mut other_tenant = authed(server.port, &token("visitor-3", Some("b"), true)).await;
    assert_eq!(batch_429s(&mut other_tenant, 60).await, 0);
    let mut user = authed(server.port, &token("visitor-4", Some("a"), false)).await;
    assert_eq!(batch_429s(&mut user, 60).await, 0);
}

#[tokio::test]
async fn a_reconnect_does_not_refill_the_budget() {
    let server = boot(true).await;
    let alice = token("alice", Some("a"), false);
    let mut a = authed(server.port, &alice).await;
    assert_eq!(batch_429s(&mut a, 100).await, 0, "drain");
    a.close(None).await.expect("close is sent");
    drop(a);

    let mut c = authed(server.port, &alice).await;
    assert_eq!(
        batch_429s(&mut c, 60).await,
        1,
        "a new connection of the principal finds the budget still spent"
    );
}

#[tokio::test]
async fn no_auth_connections_from_one_address_share_one_budget() {
    let server = boot(false).await;
    let mut a = connect(server.port).await;
    let mut b = connect(server.port).await;
    assert_eq!(batch_429s(&mut a, 60).await, 0);
    assert_eq!(
        batch_429s(&mut b, 60).await,
        1,
        "anonymous callers of one address share its budget"
    );
}

#[tokio::test]
async fn an_in_band_refresh_is_charged_to_the_shared_budget() {
    let server = boot(true).await;
    let alice = token("alice", Some("a"), false);
    let mut a = authed(server.port, &alice).await;
    let mut b = authed(server.port, &alice).await;
    // Drain, and learn that the drain was charged from the 429 of one more
    // operation, without waiting long enough for a token to refill.
    send(&mut a, &op_batch(100)).await;
    send(&mut a, &op_batch(1)).await;
    read_until(
        &mut a,
        "the 429 after the drain",
        |m| matches!(m, Message::Error { payload } if payload.code == 429),
    )
    .await;

    send(&mut b, &auth(&alice)).await;
    let seen = quiet(&mut b).await;
    assert_eq!(rate_limited(&seen), 1, "the refresh is refused: {seen:?}");
    assert!(
        !seen.iter().any(|m| matches!(m, Message::AuthAck(_))),
        "a refused refresh is not acknowledged: {seen:?}"
    );

    // The quiet period has refilled at least one token: the refresh, sent
    // again on the same connection, is acknowledged.
    send(&mut b, &auth(&alice)).await;
    read_until(&mut b, "AUTH_ACK", |m| matches!(m, Message::AuthAck(_))).await;
    assert_eq!(
        batch_429s(&mut b, 50).await,
        1,
        "a batch larger than what refilled is still refused"
    );
}

#[tokio::test]
async fn an_untrusted_forwarded_header_does_not_split_the_budget() {
    let server = boot_with(false, false).await;
    let mut a = connect_forwarded(server.port, Some("10.0.0.1")).await;
    let mut b = connect_forwarded(server.port, Some("10.0.0.2")).await;
    assert_eq!(batch_429s(&mut a, 60).await, 0);
    assert_eq!(
        batch_429s(&mut b, 60).await,
        1,
        "without a trusted proxy the header is ignored: both are the peer 127.0.0.1"
    );
}

#[tokio::test]
async fn a_trusted_forwarded_header_is_the_client_address() {
    // The forwarded address equal to the peer's is the same caller as a
    // connection without the header, which is keyed by its peer.
    let server = boot_with(false, true).await;
    let mut a = connect_forwarded(server.port, Some("127.0.0.1")).await;
    let mut b = connect_forwarded(server.port, None).await;
    assert_eq!(batch_429s(&mut a, 60).await, 0);
    assert_eq!(
        batch_429s(&mut b, 60).await,
        1,
        "the forwarded 127.0.0.1 and the peer 127.0.0.1 share one budget"
    );

    // Control: another forwarded address is another caller.
    let server = boot_with(false, true).await;
    let mut b = connect_forwarded(server.port, None).await;
    let mut a = connect_forwarded(server.port, Some("10.0.0.1")).await;
    assert_eq!(batch_429s(&mut b, 60).await, 0);
    assert_eq!(batch_429s(&mut a, 60).await, 0);
}

/// A refusal on the WebSocket path is counted under `transport="ws"`. The
/// server and the client run on one current-thread runtime inside a local
/// recorder, so every metric the server touches lands in it and no other
/// test's refusals are counted.
#[test]
fn a_websocket_refusal_is_counted() {
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let render = recorder.handle();
    metrics::with_local_recorder(&recorder, || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(async {
                let server = boot(false).await;
                let mut ws = connect(server.port).await;
                send(&mut ws, &op_batch(100)).await;
                send(&mut ws, &op_batch(1)).await;
                assert_eq!(rate_limited(&quiet(&mut ws).await), 1);
            });
    });
    let rendered = render.render();
    assert!(
        rendered.contains("topgun_op_rate_refusals_total{transport=\"ws\"} 1"),
        "{rendered}"
    );
}

#[tokio::test]
async fn websocket_and_sync_of_one_principal_share_one_budget() {
    let server = boot(true).await;
    let alice = token("alice", Some("a"), false);
    let mut ws = authed(server.port, &alice).await;
    assert_eq!(batch_429s(&mut ws, 60).await, 0);
    assert_eq!(
        sync_status(server.port, 60, Some(&alice), None).await,
        429,
        "a `/sync` request draws on the budget the socket spent"
    );
    // Control: another `sub` does not.
    let bob = token("bob", Some("a"), false);
    assert_eq!(sync_status(server.port, 60, Some(&bob), None).await, 200);
    // And the other way: the socket finds what `/sync` spent.
    let mut ws = authed(server.port, &bob).await;
    assert_eq!(batch_429s(&mut ws, 60).await, 1);
}

#[tokio::test]
async fn a_sync_flood_is_throttled() {
    let server = boot(true).await;
    let alice = token("alice", Some("a"), false);
    let started = std::time::Instant::now();
    let mut accepted = 0_u64;
    let mut refused = 0_u64;
    for _ in 0..30 {
        let response = post_sync(server.port, 10, Some(&alice), None).await;
        match response.status().as_u16() {
            200 => accepted += 1,
            429 => {
                refused += 1;
                let retry_after: u64 = response.headers()["retry-after"]
                    .to_str()
                    .expect("a visible header")
                    .parse()
                    .expect("whole seconds");
                assert!(retry_after >= 1, "{retry_after}");
            }
            other => panic!("unexpected status {other}"),
        }
    }
    let elapsed = started.elapsed().as_secs_f64();
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let covered = ((100.0 + elapsed) / 10.0).floor() as u64;
    assert!(
        (10..=covered).contains(&accepted),
        "accepted {accepted} of 30 in {elapsed} s, the budget covers {covered}"
    );
    assert_eq!(accepted + refused, 30);
}

#[tokio::test]
async fn an_anonymous_sync_request_is_keyed_by_its_address() {
    let server = boot(false).await;
    let mut ws = connect(server.port).await;
    assert_eq!(batch_429s(&mut ws, 60).await, 0);
    assert_eq!(
        sync_status(server.port, 60, None, None).await,
        429,
        "the anonymous request and the anonymous socket are one address"
    );

    // With a secret there is no anonymous caller: a refused and a missing token
    // are answered 401, also after more requests than the address has budget
    // for, so none of them was held to it.
    let server = boot(true).await;
    for _ in 0..3 {
        assert_eq!(
            sync_status(server.port, 60, Some("not-a-token"), None).await,
            401
        );
        assert_eq!(sync_status(server.port, 60, None, None).await, 401);
    }
    // Control: a verified token from that address is served.
    let alice = token("alice", Some("a"), false);
    assert_eq!(sync_status(server.port, 60, Some(&alice), None).await, 200);
}

#[tokio::test]
async fn an_untrusted_forwarded_header_does_not_split_the_sync_budget() {
    let server = boot_with(false, false).await;
    assert_eq!(
        sync_status(server.port, 60, None, Some("10.0.0.1")).await,
        200
    );
    assert_eq!(
        sync_status(server.port, 60, None, Some("10.0.0.2")).await,
        429,
        "without a trusted proxy the header is ignored: both are the peer 127.0.0.1"
    );
}

#[tokio::test]
async fn a_trusted_forwarded_header_is_the_sync_client_address() {
    let server = boot_with(false, true).await;
    let mut ws = connect_forwarded(server.port, Some("10.0.0.1")).await;
    assert_eq!(batch_429s(&mut ws, 60).await, 0);
    assert_eq!(
        sync_status(server.port, 60, None, Some("10.0.0.1")).await,
        429,
        "one forwarded address is one caller on both transports"
    );
    // Control: another forwarded address, and the peer itself, are others.
    assert_eq!(
        sync_status(server.port, 60, None, Some("10.0.0.2")).await,
        200
    );
    assert_eq!(sync_status(server.port, 60, None, None).await, 200);
}

#[tokio::test]
async fn a_guest_sync_request_is_charged_to_the_guest_address_budget() {
    let server = boot(true).await;
    let mut ws = authed(server.port, &token("visitor-1", Some("a"), true)).await;
    assert_eq!(batch_429s(&mut ws, 60).await, 0);
    let second = token("visitor-2", Some("a"), true);
    assert_eq!(
        sync_status(server.port, 60, Some(&second), None).await,
        429,
        "a fresh guest `sub` from the same address gets no fresh budget on `/sync`"
    );
    // Control: a guest of another tenant and a user are not held to it.
    let other_tenant = token("visitor-3", Some("b"), true);
    assert_eq!(
        sync_status(server.port, 60, Some(&other_tenant), None).await,
        200
    );
    let user = token("visitor-4", Some("a"), false);
    assert_eq!(sync_status(server.port, 60, Some(&user), None).await, 200);
}

/// The `/sync` counterpart of [`a_websocket_refusal_is_counted`].
#[test]
fn a_sync_refusal_is_counted() {
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let render = recorder.handle();
    metrics::with_local_recorder(&recorder, || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(async {
                let server = boot(false).await;
                assert_eq!(sync_status(server.port, 100, None, None).await, 200);
                assert_eq!(sync_status(server.port, 100, None, None).await, 429);
            });
    });
    let rendered = render.render();
    assert!(
        rendered.contains("topgun_op_rate_refusals_total{transport=\"http\"} 1"),
        "{rendered}"
    );
    assert!(
        rendered.contains("topgun_op_rate_refusals_total{transport=\"ws\"} 0"),
        "{rendered}"
    );
}
