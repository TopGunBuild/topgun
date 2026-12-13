//! Integration test: what a client sees of a panic in an operation's handler
//! (TG-DISP-002).
//!
//! Boots `ws_upgrade_handler` behind axum over a dispatcher whose service panics
//! for one key and for one map, and observes the wire. There is one partition
//! worker, so every batch runs on the worker the panic was on; a query and a
//! `PING` run on the global worker.

use std::future::{ready, Ready};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpListener;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use topgun_core::messages::{
    ClientOp, Message, OpBatchMessage, OpBatchPayload, PingData, PongData, QueryRespMessage,
    QueryRespPayload, QuerySubMessage, QuerySubPayload,
};
use topgun_core::{SystemClock, HLC};
use topgun_server::network::handlers::AppState;
use topgun_server::service::config::ServerConfig;
use topgun_server::service::dispatch::{DispatchConfig, PartitionDispatcher};
use topgun_server::service::middleware::build_operation_pipeline;
use topgun_server::service::operation::{
    service_names, Operation, OperationError, OperationResponse,
};
use topgun_server::service::router::OperationRouter;
use topgun_server::service::OperationService;

/// The key and the map the service panics for.
const PANICS: &str = "panics";

/// Upper bound on any single wait for a frame. Its expiry fails the test.
const GUARD: Duration = Duration::from_secs(10);

/// How long a connection must stay silent for it to have sent everything.
const QUIET: Duration = Duration::from_secs(1);

type Client =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Panics for a batch holding the key [`PANICS`] and for a query of the map
/// [`PANICS`]; answers every other operation.
struct PanickingService;

impl tower::Service<Operation> for PanickingService {
    type Response = OperationResponse;
    type Error = OperationError;
    type Future = Ready<Result<OperationResponse, OperationError>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), OperationError>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, op: Operation) -> Self::Future {
        let message = match op {
            Operation::OpBatch { payload, .. } => {
                assert!(
                    payload.payload.ops.iter().all(|op| op.key != PANICS),
                    "the handler panics on a write"
                );
                return ready(Ok(OperationResponse::Empty));
            }
            Operation::QuerySubscribe { payload, .. } => {
                assert!(
                    payload.payload.map_name != PANICS,
                    "the handler panics on a query"
                );
                Message::QueryResp(QueryRespMessage {
                    payload: QueryRespPayload {
                        query_id: payload.payload.query_id,
                        ..QueryRespPayload::default()
                    },
                })
            }
            Operation::Ping { payload, .. } => Message::Pong(PongData {
                timestamp: payload.timestamp,
                server_time: payload.timestamp,
            }),
            other => unreachable!("no test sends {other:?}"),
        };
        ready(Ok(OperationResponse::Message(Box::new(message))))
    }
}

/// Boots the server and returns its port. It ends with the test's runtime.
async fn boot() -> u16 {
    let server_config = Arc::new(ServerConfig::default());
    let hlc = Arc::new(parking_lot::Mutex::new(HLC::new(
        server_config.node_id.clone(),
        Box::new(SystemClock),
    )));
    let dispatcher = PartitionDispatcher::new(
        &DispatchConfig {
            worker_count: 1,
            channel_buffer_size: 256,
        },
        || {
            let mut router = OperationRouter::new();
            router.register(service_names::CRDT, PanickingService);
            router.register(service_names::QUERY, PanickingService);
            router.register(service_names::COORDINATION, PanickingService);
            build_operation_pipeline(router, &ServerConfig::default(), None)
        },
    );
    let state = AppState {
        operation_service: Some(Arc::new(OperationService::new(hlc, server_config))),
        dispatcher: Some(Arc::new(dispatcher)),
        ..AppState::for_test()
    };

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind should succeed");
    let port = listener.local_addr().expect("local_addr").port();
    let app = axum::Router::new()
        .route(
            "/ws",
            axum::routing::get(topgun_server::network::handlers::ws_upgrade_handler),
        )
        .with_state(state);
    tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("serve should not fail");
    });
    port
}

async fn connect(port: u16) -> Client {
    let (ws, _) = connect_async(format!("ws://127.0.0.1:{port}/ws"))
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

fn decode(frame: &WsMessage) -> Option<Message> {
    match frame {
        WsMessage::Binary(bytes) => {
            Some(rmp_serde::from_slice(bytes).expect("a server frame decodes"))
        }
        _ => None,
    }
}

/// The next message the server sends.
async fn receive(ws: &mut Client, what: &str) -> Message {
    loop {
        let frame = tokio::time::timeout(GUARD, ws.next())
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
            .expect("the connection is open")
            .expect("the connection is open");
        if let Some(message) = decode(&frame) {
            return message;
        }
    }
}

/// Every message the server sends until it has been silent for [`QUIET`]. The
/// timer running out is the expected way out, not an observation.
async fn receive_rest(ws: &mut Client) -> Vec<Message> {
    let mut rest = Vec::new();
    while let Ok(Some(Ok(frame))) = tokio::time::timeout(QUIET, ws.next()).await {
        rest.extend(decode(&frame));
    }
    rest
}

fn op_batch(id: &str, key: &str) -> Message {
    Message::OpBatch(OpBatchMessage {
        payload: OpBatchPayload {
            ops: vec![ClientOp {
                id: Some(id.to_string()),
                map_name: "notes".to_string(),
                key: key.to_string(),
                ..ClientOp::default()
            }],
            ..Default::default()
        },
    })
}

fn query_sub(query_id: &str, map_name: &str) -> Message {
    Message::QuerySub(QuerySubMessage {
        payload: QuerySubPayload {
            query_id: query_id.to_string(),
            map_name: map_name.to_string(),
            ..QuerySubPayload::default()
        },
    })
}

async fn assert_acked(ws: &mut Client, id: &str) {
    send(ws, &op_batch(id, "a-key")).await;
    match receive(ws, "an OP_ACK").await {
        Message::OpAck(ack) => assert_eq!(ack.payload.last_id, id),
        other => panic!("batch {id} must be acknowledged, got {other:?}"),
    }
}

/// `TG-DISP-002` on a partition worker: the panicking batch is answered with one
/// transient error and no acknowledgement; later batches of this connection and
/// of another one are acknowledged.
#[tokio::test]
async fn a_panicking_batch_is_answered_500_and_the_next_one_is_acked() {
    let port = boot().await;
    let mut ws = connect(port).await;

    send(&mut ws, &op_batch("1", PANICS)).await;
    match receive(&mut ws, "an ERROR").await {
        Message::Error { payload } => {
            assert_eq!(
                (payload.code, payload.message.as_str()),
                (500, "internal error: the operation's handler panicked")
            );
        }
        other => panic!("the panicking batch must be answered with ERROR, got {other:?}"),
    }
    let rest = receive_rest(&mut ws).await;
    assert!(rest.is_empty(), "one ERROR and nothing else, got {rest:?}");

    assert_acked(&mut ws, "2").await;
    assert_acked(&mut connect(port).await, "3").await;
}

/// `TG-DISP-002` on the global worker: the subscribe that panics costs neither a
/// later subscribe nor the heartbeat, and is answered `QUERY_FAILED`
/// (TG-LIVE-006).
#[tokio::test]
async fn the_global_worker_answers_after_a_panicking_subscribe() {
    let mut ws = connect(boot().await).await;

    send(&mut ws, &query_sub("q1", PANICS)).await;
    match receive(&mut ws, "the QUERY_FAILED of q1").await {
        Message::QueryResp(resp) => {
            assert_eq!(resp.payload.query_id, "q1");
            assert_eq!(resp.payload.code.as_deref(), Some("QUERY_FAILED"));
            assert_eq!(
                resp.payload.error.as_deref(),
                Some("the query could not be served: internal")
            );
        }
        other => panic!("the panicking subscribe must be answered, got {other:?}"),
    }
    let quiet = receive_rest(&mut ws).await;
    assert!(
        quiet.is_empty(),
        "one QUERY_FAILED and nothing else, got {quiet:?}"
    );
    send(&mut ws, &query_sub("q2", "notes")).await;
    match receive(&mut ws, "a QUERY_RESP").await {
        Message::QueryResp(resp) => assert_eq!(resp.payload.query_id, "q2"),
        other => panic!("the later subscribe must be answered, got {other:?}"),
    }
    send(&mut ws, &Message::Ping(PingData { timestamp: 42 })).await;
    match receive(&mut ws, "a PONG").await {
        Message::Pong(pong) => assert_eq!(pong.timestamp, 42),
        other => panic!("the PING must be answered, got {other:?}"),
    }
}
