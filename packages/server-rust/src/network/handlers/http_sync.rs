//! HTTP sync endpoint handler for `MsgPack`-encoded request/response.
//!
//! Provides a POST /sync endpoint that accepts `MsgPack` bodies and returns
//! `MsgPack` responses. This is the HTTP fallback transport for clients that
//! cannot maintain a WebSocket connection (e.g., behind restrictive proxies).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::ConnectInfo;
use axum::extract::FromRequestParts;
use axum::extract::OptionalFromRequestParts;
use axum::extract::State;
use axum::http::header::{CONTENT_TYPE, RETRY_AFTER};
use axum::http::request::Parts;
use axum::http::HeaderMap;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use bytes::Bytes;
use tokio::sync::oneshot;
use tokio::time::Instant;
use topgun_core::hash_to_partition;
use topgun_core::messages::base::OpOriginFloors;
use topgun_core::messages::{
    HttpSyncAck, HttpSyncError, HttpSyncRequest, HttpSyncResponse, Message, QueryRespPayload,
    QuerySubMessage,
};
use topgun_core::Timestamp;

use super::websocket::{
    attribute_permanent_failure_per_op, dispatch_op_origin_floors, numeric_max_op_id,
    register_client_op_refusal_series, OpBatchDispatchContext, TransportKind,
};
use super::AppState;
use crate::network::rate_limit::{
    client_address, CallerKeys, Charge, METRIC_OP_RATE_REFUSALS_TOTAL,
};
use crate::service::dispatch::PartitionDispatcher;
use crate::service::domain::query::{
    count_query_sub_failure, query_sub_failed, unreadable_query, UnreadableQuery,
};
use crate::service::operation::{
    CallerOrigin, OpVerdict, Operation, OperationError, SubscribeSlot,
};

// ---------------------------------------------------------------------------
// ClientAuthError
// ---------------------------------------------------------------------------

/// Errors that can occur when extracting `ClientClaims` from a request.
#[derive(Debug)]
pub enum ClientAuthError {
    /// No Authorization header present.
    MissingToken,
    /// JWT is present but invalid, expired, or malformed.
    InvalidToken(String),
    /// JWT secret not configured on the server.
    NotConfigured,
}

impl IntoResponse for ClientAuthError {
    fn into_response(self) -> axum::response::Response {
        // The handler uses Option<ClientClaims>, so axum converts Err to None
        // and this impl is only invoked if ClientClaims is used directly (non-optional).
        // Always return a generic message here since this impl has no access to config.
        // The enforce_auth function (used by the HTTP sync handler) applies the
        // insecure_forward_auth_errors flag when constructing the response.
        let json = match &self {
            Self::MissingToken => r#"{"code":401,"message":"authentication required"}"#.to_string(),
            Self::InvalidToken(_) | Self::NotConfigured => {
                r#"{"code":401,"message":"Authentication failed"}"#.to_string()
            }
        };
        (
            StatusCode::UNAUTHORIZED,
            [("content-type", "application/json")],
            json.into_bytes(),
        )
            .into_response()
    }
}

// ---------------------------------------------------------------------------
// TokenPresence
// ---------------------------------------------------------------------------

/// Records whether an `Authorization` header was present in the request,
/// regardless of whether the token was valid.
///
/// Injected into request extensions by the `ClientClaims` extractor so the
/// handler can distinguish "no token" from "bad token" when using
/// `Option<ClientClaims>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenPresence {
    Present,
    Absent,
}

// ---------------------------------------------------------------------------
// ClientClaims
// ---------------------------------------------------------------------------

/// Axum extractor for client Bearer JWT authentication.
///
/// Unlike `AdminClaims`, this extractor:
/// - Does NOT require an `"admin"` role — any valid JWT with a `sub` claim is accepted.
/// - Is intended for use as `Option<ClientClaims>` in the handler signature so
///   missing tokens return `None` rather than rejecting the request. The handler
///   refuses such a request when the server has a secret or sets `require_auth`.
///
/// When the `Authorization` header is present (valid or invalid), the extractor
/// sets `TokenPresence::Present` in request extensions. When absent, it sets
/// `TokenPresence::Absent`. The handler reads `Extension<TokenPresence>` to
/// distinguish "no token" from "bad token".
#[derive(Debug, Clone)]
pub struct ClientClaims {
    /// The principal the token path built: `sub`, roles and, with tenancy on,
    /// the tenant. The handler uses it as is, so nothing rebuilds it.
    pub principal: topgun_core::Principal,
}

impl OptionalFromRequestParts<AppState> for ClientClaims {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Option<Self>, Self::Rejection> {
        // Extract Bearer token from Authorization header.
        let auth_header = parts
            .headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok());

        let Some(token_str) = auth_header else {
            // No Authorization header at all.
            parts.extensions.insert(TokenPresence::Absent);
            return Ok(None);
        };

        // Header present — record presence regardless of token validity.
        parts.extensions.insert(TokenPresence::Present);

        let token = token_str.strip_prefix("Bearer ").unwrap_or("").trim();

        if token.is_empty() {
            return Ok(None);
        }

        // JWT secret must be configured. If not configured, treat as no token.
        let Some(jwt_secret) = state.jwt_secret.as_deref() else {
            return Ok(None);
        };

        // The same token path as the WS handshake; a refused token is treated
        // as no token.
        match super::auth::AuthHandler::from_state(jwt_secret, state)
            .verify_token(token, state.config.jwt_clock_skew_secs)
            .await
        {
            Ok(principal) => Ok(Some(ClientClaims { principal })),
            Err(reason) => {
                tracing::debug!(reason = %reason, "HTTP client token refused");
                Ok(None)
            }
        }
    }
}

// Keep FromRequestParts for direct (non-optional) use of ClientClaims.
impl FromRequestParts<AppState> for ClientClaims {
    type Rejection = ClientAuthError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        <ClientClaims as OptionalFromRequestParts<AppState>>::from_request_parts(parts, state)
            .await
            .unwrap() // Infallible
            .ok_or(ClientAuthError::MissingToken)
    }
}

/// Content-Type header value for `MsgPack` responses.
const MSGPACK_CONTENT_TYPE: &str = "application/msgpack";

/// Returns the current wall-clock time as a `Timestamp` when the HLC is unavailable.
fn wall_clock_timestamp() -> Timestamp {
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(0))
        .unwrap_or(0);
    Timestamp {
        millis,
        counter: 0,
        node_id: String::new(),
    }
}

/// Checks auth requirements and returns an error response if authentication fails.
/// Returns `None` when the request is authorized to proceed.
///
/// When `insecure_forward_auth_errors` is `false` (the default), invalid-token
/// failures return the generic "Authentication failed" message rather than
/// implementation details. Missing-token responses always say "authentication required"
/// since that is standard HTTP semantics, not an information leak.
fn enforce_auth(
    require_auth: bool,
    token_presence: TokenPresence,
    claims: Option<&ClientClaims>,
    insecure_forward_auth_errors: bool,
) -> Option<axum::response::Response> {
    if !require_auth {
        return None;
    }
    match token_presence {
        TokenPresence::Absent => {
            let json = r#"{"code":401,"message":"authentication required"}"#.to_string();
            Some(
                (
                    StatusCode::UNAUTHORIZED,
                    [("content-type", "application/json")],
                    json.into_bytes(),
                )
                    .into_response(),
            )
        }
        TokenPresence::Present if claims.is_none() => {
            let message = if insecure_forward_auth_errors {
                "invalid or expired token"
            } else {
                "Authentication failed"
            };
            let json = format!(r#"{{"code":401,"message":"{message}"}}"#);
            Some(
                (
                    StatusCode::UNAUTHORIZED,
                    [("content-type", "application/json")],
                    json.into_bytes(),
                )
                    .into_response(),
            )
        }
        TokenPresence::Present => None,
    }
}

/// Dispatches operations through the partition pipeline and populates the response.
///
/// Shapes the shared verdict fold's outcome into the HTTP response, mirroring the
/// WebSocket frames one for one: a refusal that names an operation becomes an
/// `HttpSyncError` carrying that operation's id in `context`, and a batch-level
/// failure becomes one entry with `context: None`. The two are what the caller
/// branches on — a `Some(_)` entry is terminal for that operation, a `None` entry
/// leaves the whole batch retryable (TG-SYNC-001).
///
/// The acknowledgement follows the same four-way split the WebSocket transport
/// uses: no acknowledgement beside a batch-level error, today's `ack` with no
/// `results` when nothing was refused, **no `ack` at all** when everything was
/// refused, and an `ack` naming the accepted operations otherwise.
async fn dispatch_operations(
    ops: Vec<topgun_core::messages::ClientOp>,
    classify_svc: &crate::service::classify::OperationService,
    dispatcher: &Arc<PartitionDispatcher>,
    caller_origin: CallerOrigin,
    principal: Option<&topgun_core::Principal>,
    response: &mut HttpSyncResponse,
) {
    if ops.is_empty() {
        return;
    }

    // A refusal series that has never been incremented does not render on
    // `/metrics` at all, and an operator cannot tell an absent instrument from a
    // healthy zero. HTTP has no connection setup to hang this on, so it is done
    // on the first batch; the guard is a `Once`.
    register_client_op_refusal_series();

    let last_id = ops
        .last()
        .and_then(|op| op.id.clone())
        .unwrap_or_else(|| "unknown".to_string());

    // Group ops by partition so each group targets one partition worker.
    let mut partition_groups: HashMap<u32, Vec<topgun_core::messages::ClientOp>> = HashMap::new();
    for op in ops {
        let partition_id = hash_to_partition(&op.key);
        partition_groups.entry(partition_id).or_default().push(op);
    }

    let cx = OpBatchDispatchContext {
        classify_svc,
        dispatcher,
        transport: TransportKind::Http,
        caller_origin,
        client_id: principal.map(|p| p.id.clone()),
        // Set for the RBAC authorization middleware, exactly as the WebSocket
        // path does.
        principal: principal.cloned(),
        // One-shot request: there is no connection for a broadcast to target.
        connection_id: None,
        write_concern: None,
        timeout: None,
    };

    let mut outcome =
        attribute_permanent_failure_per_op(partition_groups.into_iter().collect(), &cx).await;

    // Attributed refusals first, so the entries a caller must act on per
    // operation precede any batch-level entry, as the frames do on the socket.
    for verdict in &outcome.refused {
        let OpVerdict::Refused {
            op_id,
            code,
            reason,
            ..
        } = verdict;
        response
            .errors
            .get_or_insert_with(Vec::new)
            .push(HttpSyncError {
                code: *code,
                message: reason.clone(),
                context: Some(op_id.clone()),
            });
    }

    // A transient error outranks a non-attributed permanent one: retrying is the
    // only response that can still change the outcome. Either way the batch stays
    // retryable, so it is reported without an `ack` and without a context.
    if let Some(err) = outcome
        .transient
        .take()
        .or_else(|| outcome.batch_error.take())
    {
        response
            .errors
            .get_or_insert_with(Vec::new)
            .push(HttpSyncError {
                code: err.wire_code(),
                message: format!("{err}"),
                context: None,
            });
        return;
    }

    // Nothing refused — today's acknowledgement, unchanged. This branch MUST stay
    // ahead of the one below: the fold populates `accepted` only once something
    // was refused, so an empty `accepted` here means "not computed", not "nothing
    // was accepted".
    if outcome.refused.is_empty() {
        response.ack = Some(HttpSyncAck {
            last_id,
            results: None,
        });
        return;
    }

    // Every id-bearing operation was refused: the per-operation entries are the
    // whole answer. No `ack`, and no context-less error to go with it — the
    // caller processes `ack` only when present and does not retry on its absence.
    let Some(last_accepted) = outcome.accepted.last() else {
        return;
    };
    let partial_last_id =
        numeric_max_op_id(&outcome.accepted).unwrap_or_else(|| last_accepted.op_id.clone());

    response.ack = Some(HttpSyncAck {
        last_id: partial_last_id,
        results: Some(std::mem::take(&mut outcome.accepted)),
    });
}

/// How long the queries of one request may take together, counted from where the
/// handler began. It is below the 30 s after which the HTTP layer drops the
/// handler: by then the request's operations are stored, and with their
/// acknowledgement lost the client would send them again.
const QUERIES_DEADLINE: Duration = Duration::from_secs(20);

/// Answers the queries of a request, one after the other, each as the one-shot
/// `QUERY_SUB` the WebSocket serves (TG-LIVE-006). Returns one item for each
/// query with a readable `queryId`, in the order asked; one without could not be
/// told from the others and is skipped.
async fn dispatch_queries(
    items: Vec<rmpv::Value>,
    classify_svc: &crate::service::classify::OperationService,
    dispatcher: &Arc<PartitionDispatcher>,
    caller_origin: CallerOrigin,
    principal: Option<&topgun_core::Principal>,
    deadline: Instant,
) -> Vec<QueryRespPayload> {
    let mut answers = Vec::new();
    for item in items {
        let Some(query_id) = query_id_of(&item) else {
            continue;
        };
        answers.push(match decode_query(item) {
            None => unreadable_query(&query_id, UnreadableQuery::Frame),
            Some(query) => answer_query(
                query,
                classify_svc,
                dispatcher,
                caller_origin,
                principal,
                deadline,
            )
            .await
            // Whoever builds a failure counts it: one that arrives as an answer
            // was counted by the query's own task.
            .unwrap_or_else(|error| {
                count_query_sub_failure(&error);
                query_sub_failed(&query_id, &error)
            }),
        });
    }
    answers
}

/// The `queryId` of an item of `queries`, if it is a string.
fn query_id_of(item: &rmpv::Value) -> Option<String> {
    let (_, id) = item
        .as_map()?
        .iter()
        .find(|(name, _)| name.as_str() == Some("queryId"))?;
    id.as_str().map(str::to_string)
}

/// `item` as a one-shot `QUERY_SUB`; `None` if this server cannot read it. It is
/// put back into the frame a socket would bring it in, so that both transports
/// read the same queries.
fn decode_query(item: rmpv::Value) -> Option<QuerySubMessage> {
    let frame = rmpv::Value::Map(vec![
        ("type".into(), "QUERY_SUB".into()),
        ("payload".into(), item),
    ]);
    let bytes = rmp_serde::to_vec_named(&frame).ok()?;
    match super::decode::decode_depth_checked::<Message>(&bytes) {
        Ok(Message::QuerySub(mut query)) => {
            // One answer is all a request can take.
            query.payload.snapshot_only = true;
            Some(query)
        }
        _ => None,
    }
}

/// Dispatches one query and waits for its answer, or for `deadline`.
async fn answer_query(
    query: QuerySubMessage,
    classify_svc: &crate::service::classify::OperationService,
    dispatcher: &Arc<PartitionDispatcher>,
    caller_origin: CallerOrigin,
    principal: Option<&topgun_core::Principal>,
    deadline: Instant,
) -> Result<QueryRespPayload, OperationError> {
    let overdue = || OperationError::Timeout {
        timeout_ms: u64::try_from(QUERIES_DEADLINE.as_millis()).unwrap_or(u64::MAX),
    };
    // `timeout_at` polls once also when the time is up, which would start it.
    if Instant::now() >= deadline {
        return Err(overdue());
    }
    let mut op = classify_svc
        .classify(Message::QuerySub(query), None, caller_origin)
        .map_err(|e| OperationError::Internal(anyhow::anyhow!("{e:?}")))?;
    // The authorization middleware reads it, for the policies and the tenant.
    if let Some(principal) = principal {
        op.set_principal(principal.clone());
    }
    let (answer, answered) = oneshot::channel();
    if let Operation::QuerySubscribe { ctx, .. } = &mut op {
        // No copy stays here: with one left, a sender lost on the way would be
        // noticed only at the deadline.
        ctx.subscribe_slot = Some(SubscribeSlot::for_answer(answer));
    }
    // At the deadline, and when the request is dropped, the receiver goes with
    // this future, which is what ends the query's task and its scan.
    tokio::time::timeout_at(deadline, async {
        // First the dispatch, alone: a refused operation drops the sender before
        // its error gets here, and the lost sender would hide the reason.
        dispatcher.dispatch(op).await?;
        answered.await.map_err(|_| {
            OperationError::Internal(anyhow::anyhow!("the query ended without an answer"))
        })
    })
    .await
    .unwrap_or_else(|_| Err(overdue()))
}

/// What a `/sync` request costs the caller's op budget (`TG-RATE-002`): one for
/// each operation, each query and each decoded `opOriginFloors` entry it
/// carries, at least one, so a poll that carries none of them is bounded too.
/// A floors entry of an authenticated request inserts replay evidence like an
/// applied op, so every entry is charged like one, whether or not the request
/// is authenticated (`TG-SYNC-005` (i)). A query is charged before it is decoded,
/// so one that cannot be read costs the same.
fn sync_cost(request: &HttpSyncRequest) -> u32 {
    let operations = request.operations.as_ref().map_or(0, Vec::len);
    let floors = request
        .op_origin_floors
        .as_ref()
        .map_or(0, OpOriginFloors::len);
    saturating_cost(
        operations.saturating_add(floors),
        request.queries.as_ref().map_or(0, Vec::len),
    )
}

fn saturating_cost(operations: usize, queries: usize) -> u32 {
    u32::try_from(operations.saturating_add(queries))
        .unwrap_or(u32::MAX)
        .max(1)
}

/// The answer to a request the caller's op budget does not cover.
///
/// A status, not an in-body error: a client puts the operations of a request
/// back in its queue and asks its queries again when the request fails, and an
/// in-body error would leave the queries unanswered.
fn rate_limited_response(retry_after: Duration) -> axum::response::Response {
    (
        StatusCode::TOO_MANY_REQUESTS,
        [
            (RETRY_AFTER, retry_after.as_secs().to_string()),
            (CONTENT_TYPE, "application/json".to_string()),
        ],
        r#"{"code":429,"message":"rate limit exceeded, slow down"}"#,
    )
        .into_response()
}

/// Handles POST /sync requests with `MsgPack`-encoded bodies.
///
/// Decodes the request body as `HttpSyncRequest`, dispatches its operations and
/// then its queries through the `OperationService`/`PartitionDispatcher`
/// pipeline, and returns an `HttpSyncResponse` with the server's current HLC
/// timestamp, an ack for any submitted operations and one item for each query.
/// The queries have [`QUERIES_DEADLINE`] together, so they never hold up the ack.
///
/// Returns HTTP 401 with a JSON error body when the server has a `jwt_secret`,
/// or sets `require_auth`, and the request carries no valid Bearer JWT
/// (`TG-AUTH-003`).
///
/// Returns HTTP 400 with a JSON error body when the request body is not valid
/// `MsgPack` or cannot be decoded as `HttpSyncRequest`.
///
/// Returns HTTP 429 with `Retry-After` when the caller's op budget, the one its
/// WebSocket connections draw on, does not cover the request; nothing of the
/// request is then dispatched (`TG-RATE-002`).
///
/// When `operation_service` or `dispatcher` is absent (test environments without
/// service wiring), returns a minimal response with only `server_hlc` populated.
pub async fn http_sync_handler(
    State(state): State<AppState>,
    claims: Option<ClientClaims>,
    axum::Extension(token_presence): axum::Extension<TokenPresence>,
    headers: HeaderMap,
    // Optional, so a router served without connect info still answers.
    peer: Option<axum::Extension<ConnectInfo<SocketAddr>>>,
    body: Bytes,
) -> impl IntoResponse {
    let queries_deadline = Instant::now() + QUERIES_DEADLINE;

    // A server with a secret asks for a token here as its WebSocket handshake
    // does, or this route would be the way around it (`TG-AUTH-003`). An
    // embedder can ask for one through `require_auth` as well; the server
    // binary never sets it.
    let config = state.server_config.as_ref();
    let require_auth =
        state.jwt_secret.is_some() || config.is_some_and(|sc| sc.load().security.require_auth);

    // Authentication enforcement: reject unauthenticated requests when required.
    if let Some(err_response) = enforce_auth(
        require_auth,
        token_presence,
        claims.as_ref(),
        state.config.insecure_forward_auth_errors,
    ) {
        return err_response;
    }

    // Determine caller_origin and principal based on claims.
    let caller_origin = if claims.is_some() {
        CallerOrigin::HttpClient
    } else {
        CallerOrigin::Anonymous
    };
    let principal = claims.map(|c| c.principal);

    // Obtain the server's current HLC timestamp.
    let server_hlc: Timestamp = state
        .operation_service
        .as_ref()
        .map_or_else(wall_clock_timestamp, |s| s.now());

    // Decode the request body.
    let request: HttpSyncRequest = if body.is_empty() {
        HttpSyncRequest::default()
    } else {
        match super::decode::decode_depth_checked::<HttpSyncRequest>(&body) {
            Ok(req) => req,
            Err(e) => {
                let json = format!(r#"{{"code":400,"message":"invalid MsgPack body: {e}"}}"#);
                return (
                    StatusCode::BAD_REQUEST,
                    [("content-type", "application/json")],
                    json.into_bytes(),
                )
                    .into_response();
            }
        }
    };

    // After authentication, so an unauthenticated request is answered 401, and
    // before every dispatch, so a refused request applies nothing.
    let client_addr = client_address(
        peer.map(|axum::Extension(info)| info.0),
        &headers,
        state.config.trust_forwarded_for,
    );
    if let Charge::Refused { retry_after } = state
        .op_budgets
        .handle(&CallerKeys::for_caller(principal.as_ref(), client_addr))
        .charge(sync_cost(&request))
    {
        metrics::counter!(METRIC_OP_RATE_REFUSALS_TOTAL, "transport" => "http").increment(1);
        return rate_limited_response(retry_after);
    }

    // When neither service is wired, return a minimal response with only server_hlc.
    let (Some(classify_svc), Some(dispatcher)) =
        (state.operation_service.as_ref(), state.dispatcher.as_ref())
    else {
        return msgpack_response(&HttpSyncResponse {
            server_hlc,
            ..Default::default()
        });
    };

    let mut http_response = HttpSyncResponse {
        server_hlc,
        ..Default::default()
    };

    // Before the request's ops, so they see the floors raised; dispatched
    // even when the request carries no op, since floors often come alone.
    dispatch_op_origin_floors(
        classify_svc,
        dispatcher,
        request.op_origin_floors.as_ref(),
        caller_origin,
        principal.as_ref(),
        None,
    )
    .await;

    if let Some(ops) = request.operations {
        dispatch_operations(
            ops,
            classify_svc,
            dispatcher,
            caller_origin,
            principal.as_ref(),
            &mut http_response,
        )
        .await;
    }

    // After the operations, so that a query sees those of its own request.
    if let Some(queries) = request.queries {
        let answers = dispatch_queries(
            queries,
            classify_svc,
            dispatcher,
            caller_origin,
            principal.as_ref(),
            queries_deadline,
        )
        .await;
        http_response.query_results = (!answers.is_empty()).then_some(answers);
    }

    msgpack_response(&http_response)
}

/// Serializes `response` as `MsgPack` and wraps it in an HTTP 200 response.
fn msgpack_response(response: &HttpSyncResponse) -> axum::response::Response {
    match rmp_serde::to_vec_named(response) {
        Ok(bytes) => (
            StatusCode::OK,
            [("content-type", MSGPACK_CONTENT_TYPE)],
            bytes,
        )
            .into_response(),
        Err(e) => {
            let json = format!(r#"{{"code":500,"message":"serialization error: {e}"}}"#);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                [("content-type", "application/json")],
                json.into_bytes(),
            )
                .into_response()
        }
    }
}

#[cfg(test)]
#[allow(
    clippy::cast_sign_loss,
    clippy::field_reassign_with_default,
    clippy::doc_markdown,
    clippy::ignored_unit_patterns
)]
mod tests {
    use super::*;
    use crate::network::handlers::auth::AuthHandler;
    use crate::network::NetworkConfig;
    use arc_swap::ArcSwap;
    use jsonwebtoken::{EncodingKey, Header};
    use serde::Serialize;
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};
    use topgun_core::messages::HttpSyncRequest;
    use topgun_core::types::PrincipalKind;
    use topgun_core::Timestamp;

    const TEST_SECRET: &str = "test-http-sync-secret";

    /// Minimal claims struct for building test tokens.
    #[derive(Serialize)]
    struct TestClaims {
        sub: Option<String>,
        exp: u64,
    }

    /// Encode a JWT token with HS256 for testing.
    fn make_token(sub: Option<&str>, exp_offset_secs: i64) -> String {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock should be after epoch")
            .as_secs();
        let exp = if exp_offset_secs >= 0 {
            now + exp_offset_secs as u64
        } else {
            now.saturating_sub((-exp_offset_secs) as u64)
        };
        let claims = TestClaims {
            sub: sub.map(str::to_owned),
            exp,
        };
        jsonwebtoken::encode(
            &Header::default(),
            &claims,
            &EncodingKey::from_secret(TEST_SECRET.as_bytes()),
        )
        .expect("test token encoding should not fail")
    }

    fn test_state() -> AppState {
        AppState::for_test()
    }

    fn test_state_with_auth(require_auth: bool) -> AppState {
        use crate::service::config::ServerConfig;
        use crate::service::security::SecurityConfig;
        let mut config = NetworkConfig::default();
        config.jwt_clock_skew_secs = 60;
        let server_cfg = ServerConfig {
            security: SecurityConfig {
                require_auth,
                ..SecurityConfig::default()
            },
            ..ServerConfig::default()
        };
        AppState {
            config: Arc::new(config),
            jwt_secret: Some(TEST_SECRET.to_owned()),
            server_config: Some(Arc::new(ArcSwap::from_pointee(server_cfg))),
            ..AppState::for_test()
        }
    }

    #[tokio::test]
    async fn http_sync_handler_returns_msgpack_content_type() {
        let state = test_state();
        let body = Bytes::from_static(b"");

        let response = http_sync_handler(
            State(state),
            None,
            axum::Extension(TokenPresence::Absent),
            HeaderMap::new(),
            None,
            body,
        )
        .await
        .into_response();
        let content_type = response
            .headers()
            .get("content-type")
            .expect("content-type header must be present");
        assert_eq!(content_type, "application/msgpack");
    }

    #[tokio::test]
    async fn http_sync_handler_returns_200_for_empty_body() {
        let state = test_state();
        let body = Bytes::from_static(b"");

        let response = http_sync_handler(
            State(state),
            None,
            axum::Extension(TokenPresence::Absent),
            HeaderMap::new(),
            None,
            body,
        )
        .await
        .into_response();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
    }

    #[tokio::test]
    async fn http_sync_handler_returns_valid_server_hlc_for_empty_request() {
        let state = test_state();

        // Encode a minimal HttpSyncRequest (no operations) as MsgPack.
        let req = HttpSyncRequest {
            client_id: "test-client".to_string(),
            client_hlc: Timestamp {
                millis: 1_000,
                counter: 0,
                node_id: "node-1".to_string(),
            },
            ..Default::default()
        };
        let body = Bytes::from(rmp_serde::to_vec_named(&req).unwrap());

        let response = http_sync_handler(
            State(state),
            None,
            axum::Extension(TokenPresence::Absent),
            HeaderMap::new(),
            None,
            body,
        )
        .await
        .into_response();
        assert_eq!(response.status(), axum::http::StatusCode::OK);

        let body_bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .expect("body read must succeed");
        let decoded: HttpSyncResponse =
            rmp_serde::from_slice(&body_bytes).expect("response must be valid MsgPack");

        // server_hlc.millis must be a positive wall-clock timestamp.
        assert!(
            decoded.server_hlc.millis > 0,
            "server_hlc.millis must be > 0"
        );
    }

    #[tokio::test]
    async fn http_sync_handler_returns_400_for_malformed_body() {
        let state = test_state();
        // Two bytes that are not a valid MsgPack-encoded HttpSyncRequest.
        let body = Bytes::from_static(&[0xFF, 0xFF]);

        let response = http_sync_handler(
            State(state),
            None,
            axum::Extension(TokenPresence::Absent),
            HeaderMap::new(),
            None,
            body,
        )
        .await
        .into_response();
        assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
    }

    // -----------------------------------------------------------------------
    // Auth tests (AC1-AC5)
    // -----------------------------------------------------------------------

    /// AC1: Valid Bearer JWT + require_auth=true → HTTP 200.
    #[tokio::test]
    async fn auth_valid_token_sets_http_client_origin() {
        let state = test_state_with_auth(true);
        let token = make_token(Some("user-1"), 3600);
        // Build real ClientClaims by parsing the token with the test secret.
        let principal = AuthHandler::new(TEST_SECRET.to_owned(), None)
            .verify_token(&token, 60)
            .await
            .unwrap();
        let claims = Some(ClientClaims { principal });
        let body = Bytes::from_static(b"");
        let response = http_sync_handler(
            State(state),
            claims,
            axum::Extension(TokenPresence::Present),
            HeaderMap::new(),
            None,
            body,
        )
        .await
        .into_response();
        // With valid token + require_auth=true, handler should proceed (200 since no dispatch).
        assert_eq!(
            response.status(),
            axum::http::StatusCode::OK,
            "valid token + require_auth=true must return HTTP 200"
        );
    }

    /// AC2: Present-but-invalid token + require_auth=true → HTTP 401 with generic message (default mode).
    #[tokio::test]
    async fn auth_invalid_token_rejected_when_required() {
        let state = test_state_with_auth(true);
        // Token present in header but claims=None (extractor failed validation).
        let body = Bytes::from_static(b"");
        let response = http_sync_handler(
            State(state),
            None, // token was present but invalid, so claims=None
            axum::Extension(TokenPresence::Present),
            HeaderMap::new(),
            None,
            body,
        )
        .await
        .into_response();
        assert_eq!(
            response.status(),
            axum::http::StatusCode::UNAUTHORIZED,
            "present-but-invalid token must return HTTP 401"
        );
        let body_bytes = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        let body_str = std::str::from_utf8(&body_bytes).unwrap();
        // Default mode (insecure_forward_auth_errors=false) returns a generic message.
        assert!(
            body_str.contains("Authentication failed"),
            "response body must contain 'Authentication failed' in default mode, got: {body_str}"
        );
    }

    /// AC2 (insecure mode): Present-but-invalid token + require_auth=true + insecure flag → detailed message.
    #[tokio::test]
    async fn auth_invalid_token_insecure_mode_shows_detail() {
        use crate::network::config::NetworkConfig;
        use std::sync::Arc;

        let mut base_state = test_state_with_auth(true);
        base_state.config = Arc::new(NetworkConfig {
            insecure_forward_auth_errors: true,
            ..NetworkConfig::default()
        });

        let body = Bytes::from_static(b"");
        let response = http_sync_handler(
            State(base_state),
            None,
            axum::Extension(TokenPresence::Present),
            HeaderMap::new(),
            None,
            body,
        )
        .await
        .into_response();
        assert_eq!(response.status(), axum::http::StatusCode::UNAUTHORIZED);
        let body_bytes = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        let body_str = std::str::from_utf8(&body_bytes).unwrap();
        assert!(
            body_str.contains("invalid or expired token"),
            "insecure mode must return detailed message, got: {body_str}"
        );
    }

    /// AC3: No Authorization header + require_auth=true → HTTP 401 "authentication required".
    #[tokio::test]
    async fn auth_missing_token_rejected_when_required() {
        let state = test_state_with_auth(true);
        let body = Bytes::from_static(b"");
        let response = http_sync_handler(
            State(state),
            None,
            axum::Extension(TokenPresence::Absent),
            HeaderMap::new(),
            None,
            body,
        )
        .await
        .into_response();
        assert_eq!(
            response.status(),
            axum::http::StatusCode::UNAUTHORIZED,
            "missing token + require_auth=true must return HTTP 401"
        );
        let body_bytes = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        let body_str = std::str::from_utf8(&body_bytes).unwrap();
        assert!(
            body_str.contains("authentication required"),
            "response body must contain 'authentication required', got: {body_str}"
        );
    }

    /// A secret alone asks for a token (TG-AUTH-003): `require_auth` is off, as
    /// the server binary leaves it.
    #[tokio::test]
    async fn auth_missing_token_rejected_when_a_secret_is_set() {
        let state = test_state_with_auth(false);
        let response = post_anonymous(&state, TokenPresence::Absent, Bytes::new()).await;
        assert_eq!(
            response.status(),
            axum::http::StatusCode::UNAUTHORIZED,
            "missing token on a server with a secret must return HTTP 401"
        );
    }

    /// Every `Authorization` header that verifies to no principal is the same
    /// case as none (TG-AUTH-003), through the router, so the extractor decides.
    /// The accepted rows keep the refusals from passing for another reason.
    #[tokio::test]
    #[allow(clippy::too_many_lines)] // one table of cases
    async fn a_secret_refuses_every_header_that_verifies_to_no_principal() {
        use axum::http::{header, HeaderValue, Request};
        use tower::ServiceExt;

        let encode = |secret: &str, claims: serde_json::Value| {
            jsonwebtoken::encode(
                &Header::default(),
                &claims,
                &EncodingKey::from_secret(secret.as_bytes()),
            )
            .expect("test token encoding should not fail")
        };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock should be after epoch")
            .as_secs();
        let signed = |extra: serde_json::Value| {
            let mut claims = serde_json::json!({ "sub": "u1", "org": "a", "exp": now + 3600 });
            for (name, value) in extra.as_object().expect("an object") {
                claims[name] = value.clone();
            }
            encode(TEST_SECRET, claims)
        };
        let valid = signed(serde_json::json!({}));
        let text = |value: String| Some(HeaderValue::from_str(&value).expect("a header value"));
        let bearer = |token: &str| text(format!("Bearer {token}"));

        let refused = [
            ("no header", None),
            ("a scheme and nothing else", text("Bearer ".to_string())),
            ("nonsense", bearer("not-a-token")),
            ("another scheme", text(format!("Basic {valid}"))),
            ("the scheme in lower case", text(format!("bearer {valid}"))),
            (
                "a header that is no text",
                Some(HeaderValue::from_bytes(b"Bearer \xff").expect("opaque bytes")),
            ),
            (
                "another secret",
                bearer(&encode(
                    "another-secret",
                    serde_json::json!({ "sub": "u1", "org": "a", "exp": now + 3600 }),
                )),
            ),
            (
                "expired beyond the leeway",
                bearer(&signed(serde_json::json!({ "exp": now - 120 }))),
            ),
            (
                "a tenant claim no tenant can have",
                bearer(&signed(serde_json::json!({ "org": "a.b" }))),
            ),
            (
                "a guest claim that is no boolean",
                bearer(&signed(serde_json::json!({ "guest": "true" }))),
            ),
            (
                "a link claim that is no string",
                bearer(&signed(serde_json::json!({ "tg_link": 1 }))),
            ),
            (
                "a token the validator refuses",
                bearer(&signed(serde_json::json!({ "sub": "revoked" }))),
            ),
        ];
        let accepted = [
            ("a user", bearer(&valid)),
            (
                "a guest",
                bearer(&signed(serde_json::json!({ "guest": true }))),
            ),
            (
                "expired within the leeway",
                bearer(&signed(serde_json::json!({ "exp": now - 30 }))),
            ),
        ];

        let mut config = NetworkConfig::default();
        config.jwt_clock_skew_secs = 60;
        config.tenant_claim = Some("org".to_string());
        config.guest_claim = Some("guest".to_string());
        let app = axum::Router::new()
            .route("/sync", axum::routing::post(http_sync_handler))
            .with_state(AppState {
                config: Arc::new(config),
                jwt_secret: Some(TEST_SECRET.to_owned()),
                auth_validator: Some(Arc::new(
                    |ctx: &crate::network::handlers::auth_validator::AuthValidationContext| {
                        if ctx.user_id == "revoked" {
                            Err("revoked".to_string())
                        } else {
                            Ok(())
                        }
                    },
                )),
                ..AppState::for_test()
            });
        let mut answers = Vec::new();
        let mut expected = Vec::new();
        let cases = refused
            .into_iter()
            .map(|case| (case, StatusCode::UNAUTHORIZED))
            .chain(accepted.into_iter().map(|case| (case, StatusCode::OK)));
        for ((label, authorization), status) in cases {
            let mut request = Request::post("/sync")
                .body(axum::body::Body::from(encoded(&HttpSyncRequest::default())))
                .expect("a valid request");
            if let Some(value) = authorization {
                request.headers_mut().insert(header::AUTHORIZATION, value);
            }
            let response = app
                .clone()
                .oneshot(request)
                .await
                .expect("the router is infallible");
            answers.push((label, response.status()));
            expected.push((label, status));
        }
        assert_eq!(answers, expected);
    }

    /// AC5: Valid Bearer JWT + require_auth=false → HTTP 200.
    #[tokio::test]
    async fn auth_valid_token_optional_auth_uses_http_client() {
        let state = test_state_with_auth(false);
        let token = make_token(Some("user-2"), 3600);
        let principal = AuthHandler::new(TEST_SECRET.to_owned(), None)
            .verify_token(&token, 60)
            .await
            .unwrap();
        let claims = Some(ClientClaims { principal });
        let body = Bytes::from_static(b"");
        let response = http_sync_handler(
            State(state),
            claims,
            axum::Extension(TokenPresence::Present),
            HeaderMap::new(),
            None,
            body,
        )
        .await
        .into_response();
        assert_eq!(
            response.status(),
            axum::http::StatusCode::OK,
            "valid token + require_auth=false must return HTTP 200"
        );
    }

    // -----------------------------------------------------------------------
    // AuthValidator integration tests
    // -----------------------------------------------------------------------

    /// Helper: build a minimal AppState with a jwt_secret and optional validator.
    fn test_state_with_validator(
        validator: Option<
            std::sync::Arc<dyn crate::network::handlers::auth_validator::AuthValidator>,
        >,
    ) -> AppState {
        let mut config = crate::network::config::NetworkConfig::default();
        config.jwt_clock_skew_secs = 60;
        AppState {
            config: Arc::new(config),
            jwt_secret: Some(TEST_SECRET.to_owned()),
            auth_validator: validator,
            ..AppState::for_test()
        }
    }

    /// AC2: A rejecting AuthValidator causes ClientClaims extractor to return None.
    #[tokio::test]
    async fn client_claims_rejecting_validator_returns_none() {
        use axum::http::{header, Request};

        let validator = Arc::new(
            |_ctx: &crate::network::handlers::auth_validator::AuthValidationContext| {
                Err("revoked".to_string())
            },
        );
        let state = test_state_with_validator(Some(validator));
        let token = make_token(Some("user-revoked"), 3600);
        let req = Request::builder()
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(())
            .expect("request construction should not fail");
        let (mut parts, _) = req.into_parts();
        let result = <ClientClaims as axum::extract::OptionalFromRequestParts<AppState>>::from_request_parts(&mut parts, &state).await;
        assert!(result.is_ok(), "extractor should be infallible");
        assert!(
            result.unwrap().is_none(),
            "rejecting validator should cause None"
        );
    }

    /// `/sync` logs the refusal of a token nobody signed as one bounded line.
    #[tokio::test]
    async fn an_unsigned_token_cannot_write_its_own_log_line() {
        use crate::network::handlers::auth::refusal_log::{forged_token, LogCapture};

        let state = test_state_with_auth(true);
        let (mut parts, _) = axum::http::Request::builder()
            .header(
                axum::http::header::AUTHORIZATION,
                format!("Bearer {}", forged_token()),
            )
            .body(())
            .unwrap()
            .into_parts();
        let log = LogCapture::start(tracing::Level::DEBUG);
        let claims = <ClientClaims as OptionalFromRequestParts<AppState>>::from_request_parts(
            &mut parts, &state,
        )
        .await
        .unwrap();
        assert!(claims.is_none());
        let line = log.one_line_for_the_forged_token("/sync");
        assert!(line.contains("HTTP client token refused"), "{line:?}");
    }

    /// AC4: When auth_validator is None, valid token is accepted (no regression).
    #[tokio::test]
    async fn client_claims_no_validator_accepts_valid_token() {
        use axum::http::{header, Request};

        let state = test_state_with_validator(None);
        let token = make_token(Some("user-ok"), 3600);
        let req = Request::builder()
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(())
            .expect("request construction should not fail");
        let (mut parts, _) = req.into_parts();
        let result = <ClientClaims as axum::extract::OptionalFromRequestParts<AppState>>::from_request_parts(&mut parts, &state).await;
        assert!(result.is_ok(), "extractor should be infallible");
        let claims = result.unwrap();
        assert!(claims.is_some(), "no validator should accept valid token");
        assert_eq!(claims.unwrap().principal.id, "user-ok");
    }

    // -----------------------------------------------------------------------
    // Per-operation verdicts on the HTTP transport
    // -----------------------------------------------------------------------

    use crate::network::connection::ConnectionRegistry;
    use crate::service::config::ServerConfig;
    use crate::service::dispatch::DispatchConfig;
    use crate::service::domain::crdt::CrdtService;
    use crate::service::domain::query::QueryRegistry;
    use crate::service::domain::schema::SchemaService;
    use crate::service::middleware::pipeline::build_operation_pipeline;
    use crate::service::operation::{service_names, Operation, OperationError, OperationResponse};
    use crate::service::policy::{
        InMemoryPolicyStore, PermissionAction, PermissionPolicy, PolicyEffect, PolicyEvaluator,
        PolicyStore,
    };
    use crate::service::router::OperationRouter;
    use crate::service::security::{SecurityConfig, WriteAdmission};
    use crate::storage::datastores::NullDataStore;
    use crate::storage::factory::RecordStoreFactory;
    use crate::storage::impls::StorageConfig;
    use topgun_core::messages::base::{PredicateNode, PredicateOp};
    use topgun_core::messages::ClientOp;
    use topgun_core::{hash_to_partition, LWWRecord, Principal, SystemClock, HLC};

    /// The map every HTTP verdict test writes to. One map for all three ops, so
    /// the denied write is identified by its content and not by its map name.
    const HTTP_MAP: &str = "notes";

    /// Which operations the CRDT service of an HTTP test pipeline answers with
    /// `Overloaded` instead of running them.
    ///
    /// `Overloaded` is transient, so a shed sub-batch stays retryable and none of
    /// its operations may be attributed a verdict — which is the case the
    /// context-less error entry exists for. `All` sheds every operation; `Key`
    /// sheds only what carries that key, so an accepted sub-batch can stand
    /// beside the transient one.
    #[derive(Clone, Debug)]
    enum Shed {
        None,
        All,
        Key(String),
    }

    /// The CRDT service with the operations its [`Shed`] names answered
    /// `Overloaded`; every other operation reaches `inner`.
    #[derive(Clone)]
    struct ShedCrdt {
        shed: Shed,
        inner: Arc<CrdtService>,
    }

    impl tower::Service<Operation> for ShedCrdt {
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
            let sheds = match &self.shed {
                Shed::None => false,
                Shed::All => true,
                Shed::Key(key) => match &op {
                    Operation::OpBatch { payload, .. } => payload
                        .payload
                        .ops
                        .iter()
                        .any(|client_op| &client_op.key == key),
                    // A fallback singleton may arrive as a single write, and it
                    // must be shed like the sub-batch that held it.
                    Operation::ClientOp { payload, .. } => &payload.payload.key == key,
                    _ => false,
                },
            };
            if sheds {
                return Box::pin(async { Err(OperationError::Overloaded) });
            }
            let mut inner = Arc::clone(&self.inner);
            Box::pin(async move { tower::Service::call(&mut inner, op).await })
        }
    }

    /// Allow every write to `HTTP_MAP`, except one whose record carries
    /// `blocked: true`.
    fn deny_blocked_records() -> Vec<PermissionPolicy> {
        vec![
            PermissionPolicy {
                id: "allow-notes".to_string(),
                map_pattern: HTTP_MAP.to_string(),
                key_pattern: None,
                action: PermissionAction::Write,
                effect: PolicyEffect::Allow,
                condition: None,
            },
            PermissionPolicy {
                id: "deny-blocked".to_string(),
                map_pattern: HTTP_MAP.to_string(),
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

    /// A whole pipeline wired the way the server wires it, so the refusal comes
    /// from the real Authorization middleware.
    ///
    /// `Shed::None` registers the CRDT service itself; `All` and `Key` register a
    /// [`ShedCrdt`] over it, which is how the transient row of the mapping is
    /// exercised without a timing race.
    fn build_http_pipeline(
        shed: Shed,
        evaluator: PolicyEvaluator,
    ) -> (
        crate::service::classify::OperationService,
        Arc<PartitionDispatcher>,
    ) {
        let server_config = Arc::new(ServerConfig::default());
        let factory = Arc::new(RecordStoreFactory::new(
            StorageConfig::default(),
            Arc::new(NullDataStore),
            Vec::new(),
        ));
        let hlc = Arc::new(parking_lot::Mutex::new(HLC::new(
            "http-fold-node".to_string(),
            Box::new(SystemClock),
        )));
        let crdt = Arc::new(CrdtService::new(
            factory,
            Arc::new(ConnectionRegistry::new()),
            Arc::new(WriteAdmission::new(
                Arc::new(SecurityConfig::default()),
                Arc::clone(&hlc),
            )),
            Arc::new(QueryRegistry::new()),
            Arc::new(SchemaService::new()),
        ));

        let evaluator = Arc::new(evaluator);
        let shed_crdt = match shed {
            Shed::None => None,
            shed => Some(ShedCrdt {
                shed,
                inner: Arc::clone(&crdt),
            }),
        };

        let dispatch_config = DispatchConfig {
            worker_count: 1,
            channel_buffer_size: 64,
        };
        let dispatcher = Arc::new(PartitionDispatcher::new(&dispatch_config, || {
            let mut router = OperationRouter::new();
            if let Some(shed_crdt) = &shed_crdt {
                router.register(service_names::CRDT, shed_crdt.clone());
            } else {
                router.register(service_names::CRDT, Arc::clone(&crdt));
            }
            build_operation_pipeline(router, &server_config, Some(Arc::clone(&evaluator)))
        }));

        (
            crate::service::classify::OperationService::new(hlc, server_config),
            dispatcher,
        )
    }

    /// The evaluator over [`deny_blocked_records`].
    async fn deny_blocked_evaluator() -> PolicyEvaluator {
        let policy_store = Arc::new(InMemoryPolicyStore::new());
        for policy in deny_blocked_records() {
            policy_store
                .upsert_policy(policy)
                .await
                .expect("policy upsert");
        }
        PolicyEvaluator::new(policy_store)
    }

    /// `n` distinct keys that all hash to the SAME partition, so the batch forms
    /// exactly one sub-batch and one denied operation fails the whole group.
    fn keys_in_one_partition(n: usize) -> Vec<String> {
        keys_in_partitions(1, n).remove(0)
    }

    /// `pools` pools of `n` distinct keys each, every pool hashing to its own
    /// partition: the first `pools` partitions to collect `n` keys.
    fn keys_in_partitions(pools: usize, n: usize) -> Vec<Vec<String>> {
        let mut buckets: HashMap<u32, Vec<String>> = HashMap::new();
        let mut full = Vec::new();
        for i in 0..100_000_u32 {
            let key = format!("http-key-{i}");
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

    /// A client PUT carrying `fields` as its record value.
    fn put_op(op_id: &str, key: &str, fields: Vec<(&str, rmpv::Value)>) -> ClientOp {
        ClientOp {
            id: Some(op_id.to_string()),
            map_name: HTTP_MAP.to_string(),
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
                    node_id: "http-fold-node".to_string(),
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

    /// Runs one batch through the HTTP dispatch path and returns the response.
    async fn http_dispatch(shed: Shed, ops: Vec<ClientOp>) -> HttpSyncResponse {
        let (classify_svc, dispatcher) = build_http_pipeline(shed, deny_blocked_evaluator().await);
        let principal = Principal {
            id: "writer-1".to_string(),
            roles: vec!["user".to_string()],
            tenant: None,
            kind: PrincipalKind::User,
        };
        let mut response = HttpSyncResponse {
            server_hlc: Timestamp {
                millis: 1_700_000_000_000,
                counter: 0,
                node_id: "http-fold-node".to_string(),
            },
            ..Default::default()
        };
        dispatch_operations(
            ops,
            &classify_svc,
            &dispatcher,
            CallerOrigin::HttpClient,
            Some(&principal),
            &mut response,
        )
        .await;
        response
    }

    /// Op ids named by an acknowledgement's `results`.
    fn acked_ids(ack: &HttpSyncAck) -> Vec<String> {
        ack.results
            .as_ref()
            .expect("a partial ack names its acceptances")
            .iter()
            .map(|result| result.op_id.clone())
            .collect()
    }

    /// A mixed batch names the refused operation and acknowledges the rest.
    #[tokio::test]
    async fn http_sync_mixed_batch_names_the_refused_op_and_acks_the_rest() {
        let keys = keys_in_one_partition(3);
        let ops = vec![
            put_op("1", &keys[0], allowed_fields("first")),
            put_op("2", &keys[1], blocked_fields()),
            put_op("3", &keys[2], allowed_fields("third")),
        ];

        let response = http_dispatch(Shed::None, ops).await;

        let errors = response.errors.expect("the refusal is reported");
        assert_eq!(errors.len(), 1, "one entry, for the one refused operation");
        assert_eq!(errors[0].code, 403);
        assert_eq!(
            errors[0].context.as_deref(),
            Some("2"),
            "a per-operation refusal names the operation it refuses"
        );

        let ack = response
            .ack
            .expect("the accepted operations are acknowledged");
        assert_eq!(acked_ids(&ack), vec!["1", "3"]);
        assert_eq!(
            ack.last_id, "3",
            "lastId is the numeric max accepted id, never the refused one"
        );
    }

    /// A refusal beside accepted operations none of whose ids is decimal still
    /// ends in a partial `ack` naming them (TG-SYNC-001 clause (b')): the caller
    /// applies it by its `results` and never reads its `last_id` (TG-SYNC-004).
    #[tokio::test]
    async fn http_sync_partial_ack_is_sent_when_no_accepted_id_is_decimal() {
        let keys = keys_in_one_partition(2);
        let ops = vec![
            put_op("op-a", &keys[0], allowed_fields("first")),
            put_op("op-b", &keys[1], blocked_fields()),
        ];

        let response = http_dispatch(Shed::None, ops).await;

        let errors = response.errors.expect("the refusal is reported");
        assert_eq!(errors.len(), 1, "one entry, for the one refused operation");
        assert_eq!(errors[0].code, 403);
        assert_eq!(errors[0].context.as_deref(), Some("op-b"));

        let ack = response
            .ack
            .expect("the accepted operation is acknowledged");
        let named: Vec<(&str, bool)> = ack
            .results
            .as_ref()
            .expect("a partial ack names its acceptances")
            .iter()
            .map(|result| (result.op_id.as_str(), result.success))
            .collect();
        assert_eq!(named, vec![("op-a", true)]);
        assert_eq!(ack.last_id, "op-a", "lastId falls back to the accepted id");
    }

    /// A batch nobody refused anything in is acknowledged exactly as before: one
    /// `ack`, no `results`, no error entries.
    #[tokio::test]
    async fn http_sync_uniformly_accepted_batch_acks_without_results() {
        let keys = keys_in_one_partition(2);
        let ops = vec![
            put_op("11", &keys[0], allowed_fields("first")),
            put_op("12", &keys[1], allowed_fields("second")),
        ];

        let response = http_dispatch(Shed::None, ops).await;

        assert!(response.errors.is_none(), "nothing was refused");
        let ack = response.ack.expect("the batch is acknowledged");
        assert_eq!(ack.last_id, "12");
        assert!(
            ack.results.is_none(),
            "the hot path must not materialize a per-operation vector"
        );
    }

    /// A transient failure is one context-less error entry and no `ack` — the
    /// caller retries the whole batch, and no operation is retired.
    #[tokio::test]
    async fn http_sync_transient_reports_context_less_error_and_no_ack() {
        let keys = keys_in_one_partition(3);
        let ops = vec![
            put_op("21", &keys[0], allowed_fields("first")),
            put_op("22", &keys[1], allowed_fields("second")),
            put_op("23", &keys[2], allowed_fields("third")),
        ];

        let response = http_dispatch(Shed::All, ops).await;

        let errors = response.errors.expect("the failure is reported");
        assert_eq!(
            errors.len(),
            1,
            "one batch-level entry, not one per operation"
        );
        assert_eq!(errors[0].code, 429);
        assert!(
            errors[0].context.is_none(),
            "a transient failure says nothing about any individual operation"
        );
        assert!(
            response.ack.is_none(),
            "a failed batch is not acknowledged in part or in whole"
        );
    }

    /// Every operation refused: one entry per operation, each naming its own
    /// operation, no `ack` at all and no context-less entry beside them.
    ///
    /// The HTTP mirror of "the rejections and nothing else". A context-less entry
    /// here would make the caller retry a batch every operation of which was
    /// permanently refused.
    #[tokio::test]
    async fn http_sync_all_refused_names_every_op_and_sends_no_ack() {
        let keys = keys_in_one_partition(2);
        let ops = vec![
            put_op("31", &keys[0], blocked_fields()),
            put_op("32", &keys[1], blocked_fields()),
        ];

        let response = http_dispatch(Shed::None, ops).await;

        let errors = response.errors.expect("both refusals are reported");
        assert_eq!(errors.len(), 2, "one entry per refused operation");
        let named: Vec<Option<&str>> = errors
            .iter()
            .map(|error| error.context.as_deref())
            .collect();
        assert_eq!(named, vec![Some("31"), Some("32")]);
        for error in &errors {
            assert_eq!(error.code, 403);
        }
        assert!(
            response.ack.is_none(),
            "a batch in which everything was refused has nothing to acknowledge"
        );
    }

    /// What one generated operation is meant to meet on the HTTP path.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum GenOutcome {
        /// An allowed write to `HTTP_MAP`.
        Accept,
        /// A write the deny policy matches: refused 403 by the Authorization
        /// middleware.
        Forbidden,
        /// A write to a reserved map name: refused 400 by the Authorization
        /// middleware (TG-NAME-002).
        InvalidName,
        /// A write whose sub-batch the CRDT service sheds as `Overloaded`.
        Transient,
    }

    impl GenOutcome {
        fn refusal_code(self) -> Option<u32> {
            match self {
                Self::Forbidden => Some(403),
                Self::InvalidName => Some(400),
                Self::Accept | Self::Transient => None,
            }
        }
    }

    /// One operation of a generated batch.
    #[derive(Clone, Debug)]
    struct GenOp {
        id: String,
        outcome: GenOutcome,
        /// Which key pool, hence which partition, the key came from.
        pool: usize,
        key: String,
    }

    impl GenOp {
        fn client_op(&self) -> ClientOp {
            match self.outcome {
                GenOutcome::Accept | GenOutcome::Transient => {
                    put_op(&self.id, &self.key, allowed_fields("x"))
                }
                GenOutcome::Forbidden => put_op(&self.id, &self.key, blocked_fields()),
                GenOutcome::InvalidName => ClientOp {
                    map_name: format!("{HTTP_MAP}__backup"),
                    ..put_op(&self.id, &self.key, allowed_fields("x"))
                },
            }
        }
    }

    /// How a batch is drawn as a whole, before its operations: per-op weights
    /// alone make all-accepted and all-refused batches too rare to exercise.
    #[derive(Clone, Copy, Debug)]
    enum GenProfile {
        AllAccept,
        AllRefused,
        /// At least one `Accept` and one refusal, no `Transient`.
        Mixed,
        /// Exactly one `Transient`.
        WithTransient,
    }

    /// How the exchange ends, as the per-op model predicts it.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum ModelEnd {
        Error,
        Ack,
        Neither,
    }

    /// The verdicts TG-SYNC-001/002 promise for a batch, computed from the
    /// generated batch alone, never from the fold.
    struct VerdictModel {
        /// Refused op id → its code.
        refused: HashMap<String, u32>,
        /// Ids of the `Accept` ops the model says are applied.
        applied: Vec<String>,
        end: ModelEnd,
    }

    /// The fold's contract per sub-batch (ops sharing a partition): a sub-batch
    /// holding a refusal fails Permanently in its batch pass and falls back to
    /// singletons, which refuse exactly the refusal-kind ops; a sub-batch holding
    /// the transient op and no refusal fails Transiently and applies nothing.
    /// No schema is registered on the HTTP pipeline, so no other failure exists.
    fn http_verdict_model(batch: &[GenOp]) -> VerdictModel {
        let mut refused = HashMap::new();
        let mut applied = Vec::new();
        for pool in 0..3 {
            let sub: Vec<&GenOp> = batch.iter().filter(|op| op.pool == pool).collect();
            let auth = sub.iter().any(|op| op.outcome.refusal_code().is_some());
            let transient = sub.iter().any(|op| op.outcome == GenOutcome::Transient);
            for op in sub {
                if let (Some(code), true) = (op.outcome.refusal_code(), auth) {
                    refused.insert(op.id.clone(), code);
                }
                if op.outcome == GenOutcome::Accept && (!transient || auth) {
                    applied.push(op.id.clone());
                }
            }
        }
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

    /// The ops an HTTP caller marks synced from this body: `HttpSyncProvider`
    /// turns every entry with a `context` into an `OP_REJECTED` and passes the
    /// `ack` on, and `applyOpAck` flips, with `results`, each `success` entry
    /// whose op is not refused; without `results`, the batch's non-refused ops
    /// only when `lastId` is exactly the batch's last op id (TG-SYNC-004 (b);
    /// over HTTP no `achievedLevel` is required). A context-less entry flips
    /// nothing.
    fn http_client_flips(batch: &[GenOp], response: &HttpSyncResponse) -> Vec<String> {
        let refused: std::collections::HashSet<&str> = response
            .errors
            .iter()
            .flatten()
            .filter_map(|error| error.context.as_deref())
            .collect();
        let Some(ack) = &response.ack else {
            return Vec::new();
        };
        match &ack.results {
            Some(results) => results
                .iter()
                .filter(|result| result.success && !refused.contains(result.op_id.as_str()))
                .map(|result| result.op_id.clone())
                .collect(),
            None if batch.last().map(|op| op.id.as_str()) == Some(ack.last_id.as_str()) => batch
                .iter()
                .filter(|op| !refused.contains(op.id.as_str()))
                .map(|op| op.id.clone())
                .collect(),
            None => Vec::new(),
        }
    }

    /// A decimal op id's value in the sense of `numeric_max_op_id` (and the
    /// WebSocket model's `is_decimal`); `None` for any other spelling.
    fn decimal_value(id: &str) -> Option<u64> {
        id.parse().ok()
    }

    /// Checks one generated batch's body against the model; `Err` names the
    /// first broken clause.
    fn check_http_verdicts(
        batch: &[GenOp],
        model: &VerdictModel,
        response: &HttpSyncResponse,
    ) -> Result<(), String> {
        let errors = response.errors.as_deref().unwrap_or_default();
        let mut rejected: HashMap<String, u32> = HashMap::new();
        for error in errors {
            if let Some(id) = &error.context {
                if rejected.insert(id.clone(), error.code).is_some() {
                    return Err(format!("TG-SYNC-001 (a): {id} is named twice"));
                }
            }
        }
        if rejected != model.refused {
            return Err(format!(
                "the refused set and codes differ from the model {:?}",
                model.refused
            ));
        }
        let context_less: Vec<usize> = errors
            .iter()
            .enumerate()
            .filter(|(_, error)| error.context.is_none())
            .map(|(index, _)| index)
            .collect();
        let expected_errors = usize::from(model.end == ModelEnd::Error);
        if context_less.len() != expected_errors {
            return Err(format!(
                "{} context-less entries, the model expects {expected_errors}",
                context_less.len()
            ));
        }
        if let Some(&index) = context_less.first() {
            if index + 1 != errors.len() || errors[index].code != 429 {
                return Err(
                    "the context-less entry is not the last one, or is not the transient 429"
                        .to_string(),
                );
            }
        }
        if response.ack.is_some() != (model.end == ModelEnd::Ack) {
            return Err(format!(
                "ack present = {}, the model ends in {:?}",
                response.ack.is_some(),
                model.end
            ));
        }
        let all_ids: std::collections::BTreeSet<&str> =
            batch.iter().map(|op| op.id.as_str()).collect();
        let rejected_ids: std::collections::BTreeSet<&str> =
            rejected.keys().map(String::as_str).collect();
        if let Some(ack) = &response.ack {
            // TG-SYNC-001 (b): a `results` ack covers the ids it names; a
            // results-less one every id-bearing op of the answered batch.
            let coverage: std::collections::BTreeSet<&str> = match &ack.results {
                Some(results) => results.iter().map(|result| result.op_id.as_str()).collect(),
                None => all_ids.clone(),
            };
            if !coverage.is_disjoint(&rejected_ids) {
                return Err("TG-SYNC-002: the ack covers a refused op".to_string());
            }
            if coverage
                .union(&rejected_ids)
                .copied()
                .collect::<std::collections::BTreeSet<_>>()
                != all_ids
            {
                return Err("TG-SYNC-001 (b): ack coverage ∪ refusals ≠ the batch".to_string());
            }
        } else if model.end == ModelEnd::Neither && rejected_ids != all_ids {
            return Err("TG-SYNC-001 (b'): no ack, yet an op is not refused".to_string());
        }

        let flipped = http_client_flips(batch, response);
        if flipped.iter().any(|id| rejected.contains_key(id)) {
            return Err("TG-SYNC-002: the client marks a refused op synced".to_string());
        }
        let flipped: std::collections::BTreeSet<&str> =
            flipped.iter().map(String::as_str).collect();
        let expected: std::collections::BTreeSet<&str> = if model.end == ModelEnd::Error {
            // TG-SYNC-001 (c): an exchange that ends in an error marks nothing.
            std::collections::BTreeSet::new()
        } else {
            batch
                .iter()
                .filter(|op| op.outcome == GenOutcome::Accept)
                .map(|op| op.id.as_str())
                .collect()
        };
        if flipped != expected {
            return Err(format!(
                "the client marks {flipped:?} synced, the model expects {expected:?}"
            ));
        }
        Ok(())
    }

    /// Builds a batch from the raw draws of the property's strategy.
    #[allow(clippy::too_many_arguments)]
    fn build_gen_batch(
        pools: &[Vec<String>],
        profile: GenProfile,
        len: usize,
        kinds: &[u8],
        buckets: &[usize],
        transient_at: usize,
        decimal_ids: &[u32],
        non_decimal_density: u8,
        non_decimal_marks: &[u8],
    ) -> Vec<GenOp> {
        // Non-decimal spellings the client could send; the index suffix keeps
        // them distinct, since TG-SYNC-001 counts verdicts per id and the SDK
        // never repeats one within a batch.
        const NON_DECIMAL: [&str; 6] = ["op-a", "x1", "07a", "-3", "1.5", "abc"];
        let len = match profile {
            GenProfile::Mixed => len.max(2),
            _ => len,
        };
        let refusal = |kind: u8| {
            if kind.is_multiple_of(2) {
                GenOutcome::Forbidden
            } else {
                GenOutcome::InvalidName
            }
        };
        let mut outcomes: Vec<GenOutcome> = (0..len)
            .map(|i| match profile {
                GenProfile::AllAccept => GenOutcome::Accept,
                GenProfile::AllRefused => refusal(kinds[i]),
                GenProfile::Mixed | GenProfile::WithTransient => {
                    if kinds[i] < 50 {
                        GenOutcome::Accept
                    } else {
                        refusal(kinds[i])
                    }
                }
            })
            .collect();
        match profile {
            GenProfile::Mixed => {
                if !outcomes.contains(&GenOutcome::Accept) {
                    outcomes[0] = GenOutcome::Accept;
                }
                if !outcomes.iter().any(|o| o.refusal_code().is_some()) {
                    outcomes[len - 1] = GenOutcome::Forbidden;
                }
            }
            GenProfile::WithTransient => outcomes[transient_at % len] = GenOutcome::Transient,
            GenProfile::AllAccept | GenProfile::AllRefused => {}
        }
        let mut next_in_pool = [0_usize; 3];
        outcomes
            .into_iter()
            .enumerate()
            .map(|(i, outcome)| {
                let pool = buckets[i];
                let key = pools[pool][next_in_pool[pool]].clone();
                next_in_pool[pool] += 1;
                let id = if non_decimal_marks[i] < non_decimal_density {
                    format!("{}{i}", NON_DECIMAL[i % NON_DECIMAL.len()])
                } else {
                    decimal_ids[i].to_string()
                };
                GenOp {
                    id,
                    outcome,
                    pool,
                    key,
                }
            })
            .collect()
    }

    /// Every generated batch's HTTP body names exactly the verdicts a per-op
    /// model of the fold's contract predicts (TG-SYNC-001 (a)/(b)/(b')/(c),
    /// TG-SYNC-002), and the caller, reading the body as `HttpSyncProvider` and
    /// `applyOpAck` do, marks synced exactly the accepted ops — never a refused
    /// one, and nothing when the exchange ends in an error.
    ///
    /// Batches span up to three partitions, ids come in any order and spelling,
    /// and the transient op is aimed at one key, so an accepted sub-batch can
    /// stand beside a transient or a refused one. Excluded: id-less ops (outside
    /// TG-SYNC-001 (b)/(b') by the row's stated residue, TODO-665 item 5),
    /// duplicate ids within a batch (the SDK never sends them, and TG-SYNC-001
    /// counts verdicts per id), and `opOrigin` (replay de-duplication,
    /// TG-SYNC-005, is not this row's subject).
    ///
    /// Run under a fixed generator so a verdict is reproducible.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn http_sync_verdicts_match_a_per_op_model_for_generated_batches() {
        use proptest::prelude::*;
        use proptest::test_runner::{Config, RngAlgorithm, TestCaseError, TestRng, TestRunner};
        use std::cell::Cell;

        let pools = keys_in_partitions(3, 12);
        let profile = prop_oneof![
            11 => Just(GenProfile::AllAccept),
            5 => Just(GenProfile::AllRefused),
            13 => Just(GenProfile::Mixed),
            12 => Just(GenProfile::WithTransient),
        ];
        let decimal_ids = proptest::collection::btree_set(0_u32..100_000, 12)
            .prop_map(|ids| ids.into_iter().collect::<Vec<_>>())
            .prop_shuffle();
        let case = (
            profile,
            1_usize..=12,
            proptest::collection::vec(0_u8..100, 12),
            proptest::collection::vec(0_usize..3, 12),
            0_usize..12,
            decimal_ids,
            0_u8..=4,
            proptest::collection::vec(0_u8..4, 12),
        );

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime");
        let partial_beside_accepted_sub_batch = Cell::new(0_u32);
        let results_less_last_is_not_max = Cell::new(0_u32);
        let transient_beside_decimal_applied = Cell::new(0_u32);
        let all_refused = Cell::new(0_u32);
        let partial_without_decimal_accepted = Cell::new(0_u32);

        let mut runner = TestRunner::new_with_rng(
            Config {
                cases: 1024,
                failure_persistence: None,
                ..Config::default()
            },
            TestRng::deterministic_rng(RngAlgorithm::ChaCha),
        );
        runner
            .run(
                &case,
                |(profile, len, kinds, buckets, transient_at, ids, density, marks)| {
                    let batch = build_gen_batch(
                        &pools,
                        profile,
                        len,
                        &kinds,
                        &buckets,
                        transient_at,
                        &ids,
                        density,
                        &marks,
                    );
                    let model = http_verdict_model(&batch);
                    let shed = batch
                        .iter()
                        .find(|op| op.outcome == GenOutcome::Transient)
                        .map_or(Shed::None, |op| Shed::Key(op.key.clone()));
                    let ops = batch.iter().map(GenOp::client_op).collect();
                    let response = rt.block_on(http_dispatch(shed, ops));
                    check_http_verdicts(&batch, &model, &response).map_err(|clause| {
                        TestCaseError::fail(format!(
                            "{clause}\nbatch: {batch:?}\nbody: errors {:?}, ack {:?}",
                            response.errors, response.ack
                        ))
                    })?;

                    // Each counter counts only the cases its mutant can change.
                    let accepted: Vec<&GenOp> = batch
                        .iter()
                        .filter(|op| op.outcome == GenOutcome::Accept)
                        .collect();
                    let partial = model.end == ModelEnd::Ack && !model.refused.is_empty();
                    if partial
                        && accepted.iter().any(|op| {
                            !batch.iter().any(|other| {
                                other.pool == op.pool && other.outcome.refusal_code().is_some()
                            })
                        })
                    {
                        partial_beside_accepted_sub_batch
                            .set(partial_beside_accepted_sub_batch.get() + 1);
                    }
                    if partial && accepted.iter().all(|op| decimal_value(&op.id).is_none()) {
                        partial_without_decimal_accepted
                            .set(partial_without_decimal_accepted.get() + 1);
                    }
                    if model.end == ModelEnd::Ack && model.refused.is_empty() {
                        let max = batch
                            .iter()
                            .filter_map(|op| decimal_value(&op.id).map(|n| (n, &op.id)))
                            .max_by_key(|(n, _)| *n);
                        if max.is_some_and(|(_, id)| Some(id) != batch.last().map(|op| &op.id)) {
                            results_less_last_is_not_max
                                .set(results_less_last_is_not_max.get() + 1);
                        }
                    }
                    if model.end == ModelEnd::Error
                        && !model.refused.is_empty()
                        && model.applied.iter().any(|id| decimal_value(id).is_some())
                    {
                        transient_beside_decimal_applied
                            .set(transient_beside_decimal_applied.get() + 1);
                    }
                    if model.end == ModelEnd::Neither {
                        all_refused.set(all_refused.get() + 1);
                    }
                    Ok(())
                },
            )
            .expect("every generated batch gets the modelled verdicts");

        let counts = [
            (
                "partial ack beside an accepted sub-batch",
                partial_beside_accepted_sub_batch.get(),
                150,
            ),
            (
                "results-less ack whose last id is not the decimal max",
                results_less_last_is_not_max.get(),
                150,
            ),
            (
                "transient beside a refusal and a decimal applied op",
                transient_beside_decimal_applied.get(),
                100,
            ),
            ("all refused", all_refused.get(), 100),
            (
                "partial ack with no decimal accepted id",
                partial_without_decimal_accepted.get(),
                100,
            ),
        ];
        eprintln!("vacuity counters: {counts:?}");
        for (what, count, floor) in counts {
            assert!(
                count >= floor,
                "{what}: {count} cases, at least {floor} needed"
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
    async fn http_sync_a_results_less_ack_names_the_batch_s_last_id_not_its_largest() {
        let batch: Vec<GenOp> = ["10", "11", "8"]
            .iter()
            .enumerate()
            .map(|(index, id)| pinned_op(id, GenOutcome::Accept, 0, index))
            .collect();

        let response =
            http_dispatch(Shed::None, batch.iter().map(GenOp::client_op).collect()).await;

        assert!(response.errors.is_none(), "nothing refused");
        let ack = response.ack.as_ref().expect("the batch is acknowledged");
        assert!(ack.results.is_none(), "nothing refused, no results");
        assert_eq!(ack.last_id, "8", "lastId is the batch's last id");
        assert_eq!(http_client_flips(&batch, &response), vec!["10", "11", "8"]);
    }

    /// A transient failure ends the exchange in a context-less error and no
    /// `ack`, even when other ops of the batch were refused and the rest
    /// applied: no op of such an exchange is marked synced (TG-SYNC-001 (c)).
    #[tokio::test]
    async fn http_sync_a_transient_failure_beside_a_partly_refused_batch_acknowledges_nothing() {
        let batch = vec![
            pinned_op("0", GenOutcome::Transient, 0, 0),
            pinned_op("1", GenOutcome::Accept, 0, 1),
            pinned_op("2", GenOutcome::Forbidden, 0, 2),
            pinned_op("3", GenOutcome::Accept, 0, 3),
        ];

        let response = http_dispatch(
            Shed::Key(batch[0].key.clone()),
            batch.iter().map(GenOp::client_op).collect(),
        )
        .await;

        let errors: Vec<(Option<&str>, u32)> = response
            .errors
            .iter()
            .flatten()
            .map(|error| (error.context.as_deref(), error.code))
            .collect();
        assert_eq!(errors, vec![(Some("2"), 403), (None, 429)]);
        assert!(response.ack.is_none(), "no ack beside a transient error");
        assert!(http_client_flips(&batch, &response).is_empty());
    }

    // -----------------------------------------------------------------------
    // Tenant claim on HTTP `/sync`
    // -----------------------------------------------------------------------

    /// Stands in for the CRDT and the query service and records the principal of
    /// every operation the handler dispatched, which is the principal the handler
    /// itself built from the extractor's claims.
    #[derive(Clone, Default)]
    struct RecordPrincipal(Arc<std::sync::Mutex<Vec<Option<Principal>>>>);

    impl tower::Service<Operation> for RecordPrincipal {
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
            self.0
                .lock()
                .expect("recorder lock")
                .push(op.ctx().principal.clone());
            Box::pin(async { Ok(OperationResponse::Empty) })
        }
    }

    /// An `AppState` whose `/sync` pipeline ends in a `RecordPrincipal`.
    fn tenant_state(
        require_auth: bool,
        tenant_claim: Option<&str>,
        validator: Option<Arc<dyn crate::network::handlers::auth_validator::AuthValidator>>,
    ) -> (AppState, RecordPrincipal) {
        let recorder = RecordPrincipal::default();
        let server_config = Arc::new(ServerConfig::default());
        let hlc = Arc::new(parking_lot::Mutex::new(HLC::new(
            "http-tenant-node".to_string(),
            Box::new(SystemClock),
        )));
        let dispatch_config = DispatchConfig {
            worker_count: 1,
            channel_buffer_size: 64,
        };
        let dispatcher = {
            let recorder = recorder.clone();
            let server_config = Arc::clone(&server_config);
            Arc::new(PartitionDispatcher::new(&dispatch_config, move || {
                let mut router = OperationRouter::new();
                router.register(service_names::CRDT, recorder.clone());
                router.register(service_names::QUERY, recorder.clone());
                build_operation_pipeline(router, &server_config, None)
            }))
        };
        let mut config = crate::network::config::NetworkConfig::default();
        config.jwt_clock_skew_secs = 60;
        config.tenant_claim = tenant_claim.map(str::to_owned);
        let security = ServerConfig {
            security: SecurityConfig {
                require_auth,
                ..SecurityConfig::default()
            },
            ..ServerConfig::default()
        };
        let state = AppState {
            config: Arc::new(config),
            jwt_secret: Some(TEST_SECRET.to_owned()),
            auth_validator: validator,
            server_config: Some(Arc::new(ArcSwap::from_pointee(security))),
            operation_service: Some(Arc::new(crate::service::classify::OperationService::new(
                hlc,
                server_config,
            ))),
            dispatcher: Some(dispatcher),
            ..AppState::for_test()
        };
        (state, recorder)
    }

    /// One `/sync` request carrying `token` and one write, through the real
    /// extractor and handler. Returns the status and the principals the
    /// pipeline saw.
    async fn sync_with_token(
        state: &AppState,
        recorder: &RecordPrincipal,
        token: &str,
    ) -> (axum::http::StatusCode, Vec<Option<Principal>>) {
        use axum::http::{header, Request};

        recorder.0.lock().expect("recorder lock").clear();
        let req = Request::builder()
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(())
            .expect("request construction should not fail");
        let (mut parts, _) = req.into_parts();
        let claims = <ClientClaims as axum::extract::OptionalFromRequestParts<AppState>>::from_request_parts(&mut parts, state)
            .await
            .expect("extractor is infallible");
        let presence = *parts
            .extensions
            .get::<TokenPresence>()
            .expect("the extractor records token presence");
        let request = HttpSyncRequest {
            client_id: "c1".to_string(),
            operations: Some(vec![put_op("op-1", "k1", allowed_fields("x"))]),
            ..Default::default()
        };
        let body = Bytes::from(rmp_serde::to_vec_named(&request).expect("encode request"));
        let response = http_sync_handler(
            State(state.clone()),
            claims,
            axum::Extension(presence),
            HeaderMap::new(),
            None,
            body,
        )
        .await
        .into_response();
        let seen = recorder.0.lock().expect("recorder lock").clone();
        (response.status(), seen)
    }

    #[tokio::test]
    async fn http_tenancy_on_refuses_every_invalid_tenant_before_the_validator() {
        use crate::network::handlers::auth::tenant_cases;
        use std::sync::atomic::Ordering;
        for (label, extra) in tenant_cases::refused() {
            let token = tenant_cases::token(TEST_SECRET, &extra);

            // Auth required: refused outright.
            let (validator, calls) = tenant_cases::counting_validator();
            let (state, recorder) = tenant_state(true, Some(tenant_cases::CLAIM), Some(validator));
            let (status, seen) = sync_with_token(&state, &recorder, &token).await;
            assert_eq!(status, axum::http::StatusCode::UNAUTHORIZED, "{label}");
            assert!(seen.is_empty(), "{label}: nothing dispatched");
            assert_eq!(
                calls.load(Ordering::SeqCst),
                0,
                "{label}: validator not called"
            );

            // `require_auth` off, as in the server binary: the secret alone
            // refuses it.
            let (validator, calls) = tenant_cases::counting_validator();
            let (state, recorder) = tenant_state(false, Some(tenant_cases::CLAIM), Some(validator));
            let (status, seen) = sync_with_token(&state, &recorder, &token).await;
            assert_eq!(status, axum::http::StatusCode::UNAUTHORIZED, "{label}");
            assert!(seen.is_empty(), "{label}: nothing dispatched");
            assert_eq!(
                calls.load(Ordering::SeqCst),
                0,
                "{label}: validator not called"
            );
        }
    }

    #[tokio::test]
    async fn http_tenancy_on_hands_the_tenant_to_the_handler_principal() {
        use crate::network::handlers::auth::tenant_cases;
        use std::sync::atomic::Ordering;
        for tenant in tenant_cases::admitted() {
            let (validator, calls) = tenant_cases::counting_validator();
            let (state, recorder) = tenant_state(true, Some(tenant_cases::CLAIM), Some(validator));
            let extra = serde_json::json!({ tenant_cases::CLAIM: tenant });
            let token = tenant_cases::token(TEST_SECRET, &extra);
            let (status, seen) = sync_with_token(&state, &recorder, &token).await;
            assert_eq!(status, axum::http::StatusCode::OK, "{tenant}");
            assert_eq!(seen.len(), 1, "{tenant}: one write dispatched");
            let principal = seen[0].as_ref().expect("dispatched with a principal");
            assert_eq!(principal.id, "u1");
            assert_eq!(principal.tenant.as_deref(), Some(tenant.as_str()));
            assert_eq!(calls.load(Ordering::SeqCst), 1, "{tenant}: validator runs");
        }
    }

    #[tokio::test]
    async fn http_tenancy_off_never_reads_the_claim() {
        use crate::network::handlers::auth::tenant_cases;
        for extra in tenant_cases::ignored_when_off() {
            let (state, recorder) = tenant_state(true, None, None);
            let token = tenant_cases::token(TEST_SECRET, &extra);
            let (status, seen) = sync_with_token(&state, &recorder, &token).await;
            assert_eq!(status, axum::http::StatusCode::OK, "{extra}");
            let principal = seen[0].as_ref().expect("dispatched with a principal");
            assert_eq!(principal.tenant, None, "{extra}");
        }
    }
    // -----------------------------------------------------------------------
    // Tenant boundary on HTTP /sync (TG-TEN-001)
    // -----------------------------------------------------------------------

    const ADMIN: &str = "admin-subject";

    fn tenant_principal(id: &str, tenant: &str) -> Principal {
        Principal {
            id: id.to_string(),
            roles: vec![],
            tenant: Some(tenant.to_string()),
            kind: PrincipalKind::User,
        }
    }

    /// With tenancy on, an HTTP operation on another tenant's map is refused
    /// on its own and one on the caller's own map is acknowledged: operations
    /// go through the same authorization middleware as WebSocket ones.
    #[tokio::test]
    async fn http_tenant_operations_on_another_tenants_map_are_refused_per_op() {
        let keys = keys_in_one_partition(2);
        let ops = vec![
            ClientOp {
                map_name: "b.notes".to_string(),
                ..put_op("51", &keys[1], allowed_fields("theirs"))
            },
            ClientOp {
                map_name: "a.notes".to_string(),
                ..put_op("52", &keys[0], allowed_fields("mine"))
            },
        ];
        let never_configured = PolicyEvaluator::new(Arc::new(InMemoryPolicyStore::new()));
        let (classify_svc, dispatcher) =
            build_http_pipeline(Shed::None, never_configured.with_tenancy(true));
        let mut response = HttpSyncResponse::default();
        dispatch_operations(
            ops,
            &classify_svc,
            &dispatcher,
            CallerOrigin::HttpClient,
            Some(&tenant_principal("user-a", "a")),
            &mut response,
        )
        .await;

        let errors = response.errors.expect("the refusal is reported");
        assert_eq!(errors.len(), 1, "got {errors:?}");
        assert_eq!(errors[0].code, 403);
        assert_eq!(errors[0].context.as_deref(), Some("51"));
        let ack = response.ack.expect("the own-map write is acknowledged");
        assert_eq!(acked_ids(&ack), vec!["52"]);
    }

    // -----------------------------------------------------------------------
    // Queries (TG-LIVE-006 (f))
    // -----------------------------------------------------------------------

    use crate::service::domain::query::{QueryService, TailEnd};
    use crate::storage::key_writer::KeyWriteToken;
    use crate::storage::record::RecordValue;
    use crate::storage::record_store::CallerProvenance;

    /// An item of `queries` that asks for every row of `map`.
    fn query_item(query_id: &str, map: &str) -> rmpv::Value {
        rmpv::Value::Map(vec![
            ("queryId".into(), query_id.into()),
            ("mapName".into(), map.into()),
            ("query".into(), rmpv::Value::Map(Vec::new())),
        ])
    }

    /// An `AppState` whose pipeline ends in the real query service, built through
    /// `with`, and in a CRDT service that accepts every write. Each of `maps`
    /// holds one row, `k`, in memory: a scan of a store blocks its thread, which
    /// a runtime with a paused clock does not allow.
    async fn query_state(
        maps: &[&str],
        evaluator: Option<PolicyEvaluator>,
        with: impl FnOnce(QueryService) -> QueryService,
    ) -> (AppState, Arc<QueryService>) {
        let factory = Arc::new(RecordStoreFactory::new(
            StorageConfig::default(),
            Arc::new(NullDataStore),
            Vec::new(),
        ));
        for map in maps {
            let store = factory.get_or_create(map, 0);
            let row = RecordValue::Lww {
                value: topgun_core::types::Value::String("v".to_string()),
                timestamp: Timestamp {
                    millis: 1_000,
                    counter: 0,
                    node_id: "n".to_string(),
                },
                ttl_ms: None,
            };
            store
                .put(
                    &KeyWriteToken::for_test(store.name(), "k"),
                    "k",
                    row,
                    CallerProvenance::Client,
                )
                .await
                .expect("seeding a store");
        }
        let queries = Arc::new(with(QueryService::new(
            Arc::new(QueryRegistry::new()),
            factory,
            Arc::new(ConnectionRegistry::new()),
            10_000,
            None,
            #[cfg(feature = "datafusion")]
            None,
        )));
        let evaluator = evaluator.map(Arc::new);
        let server_config = Arc::new(ServerConfig::default());
        let dispatch_config = DispatchConfig {
            worker_count: 1,
            channel_buffer_size: 64,
        };
        let dispatcher = PartitionDispatcher::new(&dispatch_config, || {
            let mut router = OperationRouter::new();
            router.register(service_names::CRDT, RecordPrincipal::default());
            router.register(service_names::QUERY, Arc::clone(&queries));
            build_operation_pipeline(router, &server_config, evaluator.clone())
        });
        let hlc = HLC::new("http-query-node".to_string(), Box::new(SystemClock));
        let state = AppState {
            operation_service: Some(Arc::new(crate::service::classify::OperationService::new(
                Arc::new(parking_lot::Mutex::new(hlc)),
                Arc::clone(&server_config),
            ))),
            dispatcher: Some(Arc::new(dispatcher)),
            ..AppState::for_test()
        };
        (state, queries)
    }

    /// Posts `request` as `principal` and decodes the 200 answer.
    async fn answered(
        state: &AppState,
        principal: Option<Principal>,
        request: &HttpSyncRequest,
    ) -> HttpSyncResponse {
        let presence = if principal.is_some() {
            TokenPresence::Present
        } else {
            TokenPresence::Absent
        };
        let response = http_sync_handler(
            State(state.clone()),
            principal.map(|principal| ClientClaims { principal }),
            axum::Extension(presence),
            HeaderMap::new(),
            None,
            encoded(request),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body read must succeed");
        rmp_serde::from_slice(&bytes).expect("a sync response")
    }

    fn asking(queries: Vec<rmpv::Value>) -> HttpSyncRequest {
        HttpSyncRequest {
            queries: Some(queries),
            ..sync_request(0, 0)
        }
    }

    /// Per answer its query id and, for a failed one, its error text, else how
    /// many rows it has.
    fn outcomes(response: HttpSyncResponse) -> Vec<(String, Result<usize, String>)> {
        assert_eq!(response.errors, None, "a query puts nothing into `errors`");
        response
            .query_results
            .unwrap_or_default()
            .into_iter()
            .map(|answer| {
                let outcome = match answer.error {
                    None => Ok(answer.results.len()),
                    Some(error) => {
                        assert_eq!(answer.code.as_deref(), Some("QUERY_FAILED"));
                        assert!(answer.results.is_empty());
                        Err(error)
                    }
                };
                (answer.query_id, outcome)
            })
            .collect()
    }

    fn failed(query_id: &str, kind: &str) -> (String, Result<usize, String>) {
        let error = format!("the query could not be served: {kind}");
        (query_id.to_string(), Err(error))
    }

    fn rows(query_id: &str, n: usize) -> (String, Result<usize, String>) {
        (query_id.to_string(), Ok(n))
    }

    /// Runs `body` on a current-thread runtime whose clock is paused, under a
    /// recorder of its own, and returns the failures it counted, by kind.
    fn failures_of<F: std::future::Future<Output = ()>>(
        body: impl FnOnce() -> F,
    ) -> Vec<(String, String)> {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        metrics::with_local_recorder(&recorder, || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .start_paused(true)
                .build()
                .expect("runtime")
                .block_on(body());
        });
        recorder
            .handle()
            .render()
            .lines()
            .filter_map(|line| line.strip_prefix("topgun_query_sub_failures_total{kind=\""))
            .filter_map(|rest| rest.split_once("\"} "))
            .filter(|(_, count)| *count != "0")
            .map(|(kind, count)| (kind.to_string(), count.to_string()))
            .collect()
    }

    fn counted(kind: &str, n: usize) -> Vec<(String, String)> {
        vec![(kind.to_string(), n.to_string())]
    }

    /// The queries of a request end together, 20 s after it began, and do not
    /// hold up the acknowledgement of its operations: the one that runs then and
    /// the one behind it, which is never dispatched, are each answered, and
    /// counted, as timed out. The scan of the first has ended.
    #[test]
    fn queries_past_the_deadline_time_out_and_the_operations_are_acknowledged() {
        let counts = failures_of(|| async {
            let (state, queries) = query_state(&["m"], None, |svc| {
                svc.with_scan_permits(1).with_subscribe_tasks_max(1)
            })
            .await;
            let _hold = queries.test_hold_after_scan("held");
            let end = queries.test_tail_end(None, "held");
            let request = HttpSyncRequest {
                queries: Some(vec![
                    query_item("first", "m"),
                    query_item("held", "m"),
                    query_item("behind", "m"),
                ]),
                ..sync_request(1, 0)
            };
            let began = Instant::now();
            let response = answered(&state, None, &request).await;
            let took = began.elapsed();
            assert!(
                took >= Duration::from_secs(20) && took < Duration::from_millis(20_100),
                "{took:?}"
            );
            assert_eq!(response.ack.as_ref().expect("the ack").last_id, "0");
            assert_eq!(
                outcomes(response),
                vec![
                    rows("first", 1),
                    failed("held", "timeout"),
                    failed("behind", "timeout")
                ]
            );
            let dispatched: Vec<_> = state
                .dispatcher
                .as_ref()
                .expect("a dispatcher")
                .test_enqueue_log()
                .into_iter()
                .filter_map(|record| record.query_id)
                .collect();
            assert_eq!(dispatched, vec!["first", "held"]);
            assert!(matches!(end.ended().await, TailEnd::Cancelled));
            // The one task and the one scan are free again.
            let again = answered(&state, None, &asking(vec![query_item("again", "m")])).await;
            assert_eq!(outcomes(again), vec![rows("again", 1)]);
        });
        assert_eq!(counts, counted("timeout", 2));
    }

    /// A request that is dropped, as it is when its client hangs up, takes the
    /// scan of its query with it.
    #[tokio::test]
    async fn a_dropped_request_ends_its_query() {
        let (state, queries) = query_state(&["m"], None, |svc| {
            svc.with_scan_permits(1).with_subscribe_tasks_max(1)
        })
        .await;
        let mut hold = queries.test_hold_after_scan("held");
        let end = queries.test_tail_end(None, "held");
        let request = {
            let state = state.clone();
            let request = asking(vec![query_item("held", "m")]);
            tokio::spawn(async move { answered(&state, None, &request).await })
        };
        hold.wait_reached().await;
        request.abort();
        assert!(matches!(end.ended().await, TailEnd::Cancelled));
        let again = answered(&state, None, &asking(vec![query_item("again", "m")])).await;
        assert_eq!(outcomes(again), vec![rows("again", 1)]);
    }

    /// A query whose task is gone without an answer, here because the service
    /// drops the operation and says nothing, is answered at once: no time passes
    /// on the paused clock.
    #[test]
    fn a_query_that_loses_its_answer_fails_at_once() {
        let counts = failures_of(|| async {
            let (state, _) = tenant_state(false, None, None);
            let state = AppState {
                jwt_secret: None,
                ..state
            };
            let began = Instant::now();
            let response = answered(&state, None, &asking(vec![query_item("q", "m")])).await;
            assert_eq!(began.elapsed(), Duration::ZERO);
            assert_eq!(outcomes(response), vec![failed("q", "internal")]);
        });
        assert_eq!(counts, counted("internal", 1));
    }

    /// The scan's own failure is answered to its query alone, and counted once,
    /// by the task.
    #[test]
    fn a_failed_scan_fails_only_its_own_query() {
        let counts = failures_of(|| async {
            let (state, queries) = query_state(&["m"], None, |svc| svc).await;
            queries.panic_tail_once("bad");
            let request = asking(vec![query_item("bad", "m"), query_item("good", "m")]);
            let response = answered(&state, None, &request).await;
            assert_eq!(
                outcomes(response),
                vec![failed("bad", "internal"), rows("good", 1)]
            );
        });
        assert_eq!(counts, counted("internal", 1));
    }

    /// With no free subscribe task the reason the dispatch gives is the answer,
    /// not the sender that was dropped on the way to it.
    #[test]
    fn a_query_without_a_free_task_is_overloaded() {
        let counts = failures_of(|| async {
            let (state, _) = query_state(&["m"], None, |svc| svc.with_subscribe_tasks_max(0)).await;
            let response = answered(&state, None, &asking(vec![query_item("q", "m")])).await;
            assert_eq!(outcomes(response), vec![failed("q", "overloaded")]);
        });
        assert_eq!(counts, counted("overloaded", 1));
    }

    /// An item that cannot be read harms no other; one without an id that is a
    /// string is skipped.
    #[test]
    fn an_unreadable_query_is_answered_alone() {
        let counts = failures_of(|| async {
            let (state, _) = query_state(&["m"], None, |svc| svc).await;
            let id = |id: rmpv::Value| rmpv::Value::Map(vec![("queryId".into(), id)]);
            let request = asking(vec![
                id("no-map".into()),
                id(7.into()),
                "no query".into(),
                query_item("good", "m"),
            ]);
            let response = answered(&state, None, &request).await;
            let unreadable = "the query could not be read by this server".to_string();
            assert_eq!(
                outcomes(response),
                vec![("no-map".to_string(), Err(unreadable)), rows("good", 1)]
            );
        });
        assert_eq!(counts, counted("unreadable_query", 1));
    }

    /// Without the services there is nobody to answer, as for operations.
    #[tokio::test]
    async fn queries_are_skipped_without_a_pipeline() {
        let response = answered(&test_state(), None, &asking(vec![query_item("q", "m")])).await;
        assert_eq!(response.query_results, None);
        assert_eq!(response.errors, None);
    }

    /// The outcome of one query for each of `maps`, asked by `principal`.
    async fn asked(
        maps: &[&str],
        principal: Option<Principal>,
        policies: Option<Arc<dyn PolicyStore>>,
        tenancy: bool,
    ) -> Vec<(String, Result<usize, String>)> {
        let policies = policies.unwrap_or_else(|| Arc::new(InMemoryPolicyStore::new()));
        let admins = Arc::new(std::iter::once(ADMIN.to_string()).collect());
        let evaluator =
            PolicyEvaluator::with_admin_subjects(policies, admins).with_tenancy(tenancy);
        let stored = ["a.orders", "b.orders", "_topgun_device_credentials"];
        let (state, _) = query_state(&stored, Some(evaluator), |svc| svc).await;
        let queries = maps.iter().map(|map| query_item(map, map)).collect();
        outcomes(answered(&state, principal, &asking(queries)).await)
    }

    async fn policy(map_pattern: &str, effect: PolicyEffect) -> Arc<dyn PolicyStore> {
        let store = Arc::new(InMemoryPolicyStore::new());
        store
            .upsert_policy(PermissionPolicy {
                id: "p".to_string(),
                map_pattern: map_pattern.to_string(),
                key_pattern: None,
                action: PermissionAction::All,
                effect,
                condition: None,
            })
            .await
            .expect("policy upsert");
        store
    }

    /// With tenancy on, a query on another tenant's map is refused — with a
    /// never-configured policy store, with one that allows everything, and for an
    /// admin subject; the caller's own map is served. A refusal is `forbidden` in
    /// every run: the reason is the dispatch's, never the lost sender's.
    #[tokio::test]
    async fn http_tenant_query_on_another_tenants_map_is_refused_whatever_the_policy() {
        for policies in [None, Some(policy("*", PolicyEffect::Allow).await)] {
            for id in ["user-a", ADMIN] {
                let a = Some(tenant_principal(id, "a"));
                assert_eq!(
                    asked(&["b.orders", "a.orders"], a, policies.clone(), true).await,
                    vec![failed("b.orders", "forbidden"), rows("a.orders", 1)],
                    "configured={} subject={id}",
                    policies.is_some()
                );
            }
        }
    }

    /// With tenancy on a query without a tenant is refused, anonymous or not;
    /// with tenancy on or off one on a reserved map; a policy decides about the
    /// rest, for the principal the request came with.
    #[tokio::test]
    async fn http_query_without_a_tenant_on_a_reserved_map_or_against_a_policy_is_refused() {
        let user = Principal {
            id: "user".to_string(),
            roles: vec![],
            tenant: None,
            kind: PrincipalKind::User,
        };
        let admin = Principal {
            id: ADMIN.to_string(),
            ..user.clone()
        };
        for principal in [None, Some(user.clone())] {
            assert_eq!(
                asked(&["a.orders"], principal, None, true).await,
                vec![failed("a.orders", "forbidden")]
            );
        }
        let reserved = "_topgun_device_credentials";
        assert_eq!(
            asked(&[reserved, "b.orders"], Some(user.clone()), None, false).await,
            vec![failed(reserved, "forbidden"), rows("b.orders", 1)]
        );
        let closed = policy("b.orders", PolicyEffect::Deny).await;
        assert_eq!(
            asked(&["b.orders"], Some(user), Some(Arc::clone(&closed)), false).await,
            vec![failed("b.orders", "forbidden")]
        );
        assert_eq!(
            asked(&["b.orders"], Some(admin), Some(closed), false).await,
            vec![rows("b.orders", 1)]
        );
    }

    // -----------------------------------------------------------------------
    // Op budget (TG-RATE-002)
    // -----------------------------------------------------------------------

    /// `state` with a budget of `burst`, refilled at 1 per second.
    fn limited(mut state: AppState, burst: u32) -> AppState {
        let mut config = (*state.config).clone();
        config.connection.data_plane_max_ops_per_sec = 1;
        config.connection.data_plane_ops_burst = burst;
        state.op_budgets = AppState::op_budgets_for(&config);
        state.config = Arc::new(config);
        state
    }

    /// Charges `cost` to the budget of the callers these tests make: anonymous,
    /// with no peer address.
    fn spend(state: &AppState, cost: u32) -> Charge {
        state
            .op_budgets
            .handle(&CallerKeys::for_caller(None, None))
            .charge(cost)
    }

    /// A request of `ops` writes to `HTTP_MAP` and `queries` queries of it.
    fn sync_request(ops: usize, queries: usize) -> HttpSyncRequest {
        HttpSyncRequest {
            client_id: "c1".to_string(),
            operations: Some(
                (0..ops)
                    .map(|i| put_op(&i.to_string(), &format!("k{i}"), allowed_fields("x")))
                    .collect(),
            ),
            queries: Some(
                (0..queries)
                    .map(|i| query_item(&format!("q{i}"), HTTP_MAP))
                    .collect(),
            ),
            ..HttpSyncRequest::default()
        }
    }

    async fn post_anonymous(
        state: &AppState,
        presence: TokenPresence,
        body: Bytes,
    ) -> axum::response::Response {
        http_sync_handler(
            State(state.clone()),
            None,
            axum::Extension(presence),
            HeaderMap::new(),
            None,
            body,
        )
        .await
        .into_response()
    }

    fn encoded(request: &HttpSyncRequest) -> Bytes {
        Bytes::from(rmp_serde::to_vec_named(request).expect("encode request"))
    }

    #[test]
    fn a_sync_request_costs_its_operations_and_queries() {
        assert_eq!(sync_cost(&sync_request(3, 2)), 5);
        assert_eq!(sync_cost(&sync_request(3, 0)), 3);
        assert_eq!(sync_cost(&sync_request(0, 2)), 2);
    }

    #[test]
    fn an_empty_poll_costs_one() {
        assert_eq!(sync_cost(&HttpSyncRequest::default()), 1);
        assert_eq!(sync_cost(&sync_request(0, 0)), 1);
        // Charged before it is decoded.
        let unreadable = HttpSyncRequest {
            queries: Some(vec!["no query".into(); 2]),
            ..HttpSyncRequest::default()
        };
        assert_eq!(sync_cost(&unreadable), 2);
    }

    /// `n` decoded floors entries, one per distinct origin.
    fn n_floors(n: usize) -> OpOriginFloors {
        use topgun_core::messages::base::OpOrigin;
        OpOriginFloors::from_pairs((0..n).map(|i| {
            let origin = OpOrigin::from_hex(&format!("{i:032x}")).expect("a valid origin");
            (origin, 7)
        }))
    }

    /// Every floors entry inserts replay evidence like an operation does, so it
    /// is charged like one (TG-RATE-002 (f), TG-SYNC-005 (i)).
    #[test]
    fn a_sync_requests_floors_entries_are_charged() {
        let floors_only = HttpSyncRequest {
            op_origin_floors: Some(n_floors(64)),
            ..sync_request(0, 0)
        };
        assert_eq!(sync_cost(&floors_only), 64);
        let mixed = HttpSyncRequest {
            op_origin_floors: Some(n_floors(3)),
            ..sync_request(2, 1)
        };
        assert_eq!(sync_cost(&mixed), 6);
        let empty = HttpSyncRequest {
            op_origin_floors: Some(n_floors(0)),
            ..HttpSyncRequest::default()
        };
        assert_eq!(sync_cost(&empty), 1);
    }

    #[test]
    fn a_huge_request_cost_saturates() {
        assert_eq!(saturating_cost(usize::MAX, 1), u32::MAX);
        assert_eq!(saturating_cost(u32::MAX as usize, 1), u32::MAX);
        assert_eq!(saturating_cost(u32::MAX as usize - 1, 1), u32::MAX);
    }

    /// Paused time: no token refills while the test runs.
    #[tokio::test(start_paused = true)]
    async fn a_refused_sync_request_is_429_with_retry_after_and_dispatches_nothing() {
        let (state, recorder) = tenant_state(false, None, None);
        let state = limited(
            AppState {
                // Without a secret, so that the anonymous request is served.
                jwt_secret: None,
                ..state
            },
            10,
        );
        let body = encoded(&sync_request(2, 2));

        // Control: a request the budget covers reaches both dispatches.
        let response = post_anonymous(&state, TokenPresence::Absent, body.clone()).await;
        assert_eq!(response.status(), StatusCode::OK);
        // One dispatch per partition group: how the operations fall is the
        // partition hash's business. The two queries are one dispatch each.
        assert!(recorder.0.lock().expect("recorder lock").len() > 2);

        // 10 − 4 − 5 leaves 1; the request costs 4, so 3 s are missing. A cost
        // of the operations alone would miss 1 s.
        assert_eq!(spend(&state, 5), Charge::Allowed);
        recorder.0.lock().expect("recorder lock").clear();
        let response = post_anonymous(&state, TokenPresence::Absent, body).await;
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(response.headers()[RETRY_AFTER], "3");
        assert_eq!(response.headers()[CONTENT_TYPE], "application/json");
        let bytes = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .expect("body read must succeed");
        assert_eq!(
            bytes,
            r#"{"code":429,"message":"rate limit exceeded, slow down"}"#
        );
        assert!(
            recorder.0.lock().expect("recorder lock").is_empty(),
            "no operation and no query of the refused request is dispatched"
        );

        // The refusal took nothing: the one token that was left is still there.
        assert_eq!(spend(&state, 1), Charge::Allowed);
    }

    /// Paused time: no token refills between the two requests. A request of 64
    /// floors entries takes a 64-token budget whole, so the next operation is
    /// refused and nothing of it is dispatched.
    #[tokio::test(start_paused = true)]
    async fn a_sync_requests_floors_entries_drain_the_budget() {
        let (state, recorder) = tenant_state(false, None, None);
        // Without a secret, so that the anonymous request is served.
        let state = limited(
            AppState {
                jwt_secret: None,
                ..state
            },
            64,
        );

        let floors_only = HttpSyncRequest {
            op_origin_floors: Some(n_floors(64)),
            ..sync_request(0, 0)
        };
        let response = post_anonymous(&state, TokenPresence::Absent, encoded(&floors_only)).await;
        assert_eq!(response.status(), StatusCode::OK);

        recorder.0.lock().expect("recorder lock").clear();
        let response =
            post_anonymous(&state, TokenPresence::Absent, encoded(&sync_request(1, 0))).await;
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(
            recorder.0.lock().expect("recorder lock").is_empty(),
            "no operation of the refused request is dispatched"
        );
    }

    #[tokio::test]
    async fn require_auth_answers_401_before_any_charge() {
        let state = limited(test_state_with_auth(true), 10);
        assert_eq!(spend(&state, 10), Charge::Allowed);
        for presence in [TokenPresence::Absent, TokenPresence::Present] {
            let response = post_anonymous(&state, presence, Bytes::new()).await;
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{presence:?}");
        }

        // And it takes nothing from a budget that has something to take.
        let state = limited(test_state_with_auth(true), 10);
        for _ in 0..10 {
            let _ = post_anonymous(&state, TokenPresence::Absent, Bytes::new()).await;
        }
        assert_eq!(spend(&state, 10), Charge::Allowed);
    }

    /// `require_auth` unset, a secret set: the refusal comes before the body is
    /// decoded, or the malformed one would be a 400, and before the charge, or
    /// the drained budget would be a 429 and the full one would not stay full.
    #[tokio::test(start_paused = true)]
    async fn a_secret_answers_401_before_the_decoding_and_any_charge() {
        let with_secret = || AppState {
            jwt_secret: Some(TEST_SECRET.to_owned()),
            ..test_state()
        };
        let malformed = Bytes::from_static(&[0xFF, 0xFF]);
        let good = encoded(&sync_request(1, 0));

        let drained = limited(with_secret(), 10);
        assert_eq!(spend(&drained, 10), Charge::Allowed);
        let full = limited(with_secret(), 10);
        for state in [&drained, &full] {
            for presence in [TokenPresence::Absent, TokenPresence::Present] {
                for body in [&malformed, &good] {
                    let response = post_anonymous(state, presence, body.clone()).await;
                    assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{presence:?}");
                }
            }
        }
        assert_eq!(spend(&full, 10), Charge::Allowed, "nothing was charged");
    }

    /// An embedder may serve the handler with `require_auth` and no secret: no
    /// token can be verified there, so nobody is served (TG-AUTH-003). Over a
    /// real socket, as such an embedder serves it.
    #[tokio::test]
    async fn require_auth_without_a_secret_stays_401() {
        let app = axum::Router::new()
            .route("/sync", axum::routing::post(http_sync_handler))
            .with_state(AppState {
                jwt_secret: None,
                ..test_state_with_auth(true)
            });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let url = format!("http://{}/sync", listener.local_addr().expect("an address"));
        let server = tokio::spawn(async move { axum::serve(listener, app).await });

        let client = reqwest::Client::new();
        let valid = make_token(Some("user-1"), 3600);
        for token in [None, Some("not-a-token"), Some(valid.as_str())] {
            let mut request = client
                .post(&url)
                .body(encoded(&HttpSyncRequest::default()).to_vec());
            if let Some(token) = token {
                request = request.bearer_auth(token);
            }
            let response = request.send().await.expect("an answer");
            assert_eq!(response.status().as_u16(), 401);
        }
        server.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn a_malformed_body_is_not_charged() {
        let state = limited(test_state(), 10);
        for _ in 0..10 {
            let response = post_anonymous(
                &state,
                TokenPresence::Absent,
                Bytes::from_static(&[0xFF, 0xFF]),
            )
            .await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        }
        assert_eq!(spend(&state, 10), Charge::Allowed, "nothing was charged");
        // A drained budget does not change the answer either.
        let response = post_anonymous(
            &state,
            TokenPresence::Absent,
            Bytes::from_static(&[0xFF, 0xFF]),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    /// Through a router: only there does the extractor run, so only there would
    /// a mandatory peer address refuse the request.
    #[tokio::test]
    async fn a_router_without_connect_info_still_answers() {
        use tower::ServiceExt;

        let app = axum::Router::new()
            .route("/sync", axum::routing::post(http_sync_handler))
            .with_state(test_state());
        let response = app
            .oneshot(
                axum::http::Request::post("/sync")
                    .body(axum::body::Body::from(encoded(&HttpSyncRequest::default())))
                    .expect("a valid request"),
            )
            .await
            .expect("the router is infallible");
        assert_eq!(response.status(), StatusCode::OK);
    }

    // -----------------------------------------------------------------------
    // Op-origin floors: dispatched and awaited before a request's ops
    // (TG-SYNC-005)
    // -----------------------------------------------------------------------

    mod op_origin_floors {
        use super::*;
        use crate::service::domain::crdt::applied_ops::METRIC_OP_REPLAY_FLOORS;
        use crate::service::domain::journal::JournalStore;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use topgun_core::messages::base::{OpOrigin, OpOriginFloors};

        const ORIGIN_A: &str = "0123456789abcdef0123456789abcdef";
        const ORIGIN_B: &str = "fedcba9876543210fedcba9876543210";

        fn origin(hex: &str) -> OpOrigin {
            OpOrigin::from_hex(hex).expect("a valid origin")
        }

        fn floors(entries: &[(&str, u64)]) -> OpOriginFloors {
            OpOriginFloors::from_pairs(entries.iter().map(|(hex, floor)| (origin(hex), *floor)))
        }

        /// A put of `key` written by the engine `origin_hex` as its op `id`.
        fn origin_put(origin_hex: &str, id: &str, key: &str) -> ClientOp {
            ClientOp {
                op_origin: Some(origin(origin_hex)),
                ..put_op(id, key, allowed_fields(key))
            }
        }

        /// The CRDT service, counting the op-less operations it is handed: the
        /// floors operations.
        #[derive(Clone)]
        struct CountingCrdt {
            inner: Arc<CrdtService>,
            op_less: Arc<AtomicUsize>,
        }

        impl tower::Service<Operation> for CountingCrdt {
            type Response = OperationResponse;
            type Error = OperationError;
            type Future = std::pin::Pin<
                Box<
                    dyn std::future::Future<Output = Result<OperationResponse, OperationError>>
                        + Send,
                >,
            >;

            fn poll_ready(
                &mut self,
                _cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Result<(), Self::Error>> {
                std::task::Poll::Ready(Ok(()))
            }

            fn call(&mut self, op: Operation) -> Self::Future {
                if matches!(&op, Operation::OpBatch { payload, .. } if payload.payload.ops.is_empty())
                {
                    self.op_less.fetch_add(1, Ordering::SeqCst);
                }
                let mut inner = Arc::clone(&self.inner);
                Box::pin(async move { tower::Service::call(&mut inner, op).await })
            }
        }

        struct Rig {
            state: AppState,
            factory: Arc<RecordStoreFactory>,
            journal: Arc<JournalStore>,
            op_less: Arc<AtomicUsize>,
            recorder: metrics_exporter_prometheus::PrometheusRecorder,
        }

        /// A `/sync` state over the real CRDT service, whose replay index
        /// reports to a recorder of its own.
        fn rig() -> Rig {
            let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
            let server_config = Arc::new(ServerConfig::default());
            let factory = Arc::new(RecordStoreFactory::new(
                StorageConfig::default(),
                Arc::new(NullDataStore),
                Vec::new(),
            ));
            let hlc = Arc::new(parking_lot::Mutex::new(HLC::new(
                "http-floors-node".to_string(),
                Box::new(SystemClock),
            )));
            let journal = Arc::new(JournalStore::new(1_000));
            let crdt = metrics::with_local_recorder(&recorder, || {
                CrdtService::new(
                    Arc::clone(&factory),
                    Arc::new(ConnectionRegistry::new()),
                    Arc::new(WriteAdmission::new(
                        Arc::new(SecurityConfig::default()),
                        Arc::clone(&hlc),
                    )),
                    Arc::new(QueryRegistry::new()),
                    Arc::new(SchemaService::new()),
                )
            });
            let crdt = Arc::new(crdt.with_journal(Arc::clone(&journal)));
            let op_less = Arc::new(AtomicUsize::new(0));
            let dispatch_config = DispatchConfig {
                worker_count: 1,
                channel_buffer_size: 64,
            };
            let dispatcher = {
                let service = CountingCrdt {
                    inner: crdt,
                    op_less: Arc::clone(&op_less),
                };
                let server_config = Arc::clone(&server_config);
                Arc::new(PartitionDispatcher::new(&dispatch_config, move || {
                    let mut router = OperationRouter::new();
                    router.register(service_names::CRDT, service.clone());
                    build_operation_pipeline(router, &server_config, None)
                }))
            };
            let state = AppState {
                operation_service: Some(Arc::new(crate::service::classify::OperationService::new(
                    hlc,
                    server_config,
                ))),
                dispatcher: Some(dispatcher),
                ..AppState::for_test()
            };
            Rig {
                state,
                factory,
                journal,
                op_less,
                recorder,
            }
        }

        impl Rig {
            /// One `/sync` request with `body`, as `principal` (anonymous
            /// when none); its status and decoded response.
            async fn sync(
                &self,
                principal: Option<Principal>,
                body: Vec<u8>,
            ) -> (StatusCode, HttpSyncResponse) {
                let presence = if principal.is_some() {
                    TokenPresence::Present
                } else {
                    TokenPresence::Absent
                };
                let response = http_sync_handler(
                    State(self.state.clone()),
                    principal.map(|principal| ClientClaims { principal }),
                    axum::Extension(presence),
                    HeaderMap::new(),
                    None,
                    Bytes::from(body),
                )
                .await
                .into_response();
                let status = response.status();
                let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
                    .await
                    .expect("body");
                let decoded = rmp_serde::from_slice(&bytes).expect("a msgpack response");
                (status, decoded)
            }

            async fn holds(&self, key: &str) -> bool {
                self.factory
                    .get_or_create(HTTP_MAP, hash_to_partition(key))
                    .get(key, false)
                    .await
                    .expect("store read")
                    .is_some()
            }

            fn floors_held(&self) -> Option<f64> {
                self.recorder.handle().render().lines().find_map(|line| {
                    let rest = line.strip_prefix(METRIC_OP_REPLAY_FLOORS)?;
                    rest.strip_prefix(' ')?.trim().parse().ok()
                })
            }

            fn floors_dispatched(&self) -> usize {
                self.op_less.load(Ordering::SeqCst)
            }

            fn journalled(&self) -> usize {
                self.journal.read(0, 1000, None, None).0.len()
            }
        }

        fn writer() -> Principal {
            Principal {
                id: "writer-1".to_string(),
                roles: vec!["user".to_string()],
                tenant: None,
                kind: PrincipalKind::User,
            }
        }

        fn body(floors: Option<OpOriginFloors>, ops: Option<Vec<ClientOp>>) -> Vec<u8> {
            rmp_serde::to_vec_named(&HttpSyncRequest {
                client_id: "c1".to_string(),
                operations: ops,
                op_origin_floors: floors,
                ..Default::default()
            })
            .expect("encode request")
        }

        /// The request of [`body`] with `raw` in place of its floors value, so
        /// the floors go through the wire decoder.
        fn raw_body(ops: Option<Vec<ClientOp>>, raw: &rmpv::Value) -> Vec<u8> {
            let bytes = body(Some(floors(&[(ORIGIN_A, 1)])), ops);
            let mut value = rmpv::decode::read_value(&mut bytes.as_slice()).expect("read");
            let rmpv::Value::Map(entries) = &mut value else {
                panic!("a request is a map")
            };
            let slot = entries
                .iter_mut()
                .find(|(key, _)| key.as_str() == Some("opOriginFloors"))
                .expect("the request carries opOriginFloors");
            slot.1 = raw.clone();
            let mut out = Vec::new();
            rmpv::encode::write_value(&mut out, &value).expect("write");
            out
        }

        fn acked(response: &HttpSyncResponse) -> Option<&str> {
            response.ack.as_ref().map(|ack| ack.last_id.as_str())
        }

        /// Body floors raise the floor of the caller's scope, so a later resend
        /// of an op below it — over HTTP or, the scope being the principal's,
        /// one first sent over WebSocket — is acknowledged and not applied.
        #[tokio::test]
        async fn http_body_floors_raise_the_floor_for_a_later_request() {
            let rig = rig();
            let (status, response) = rig
                .sync(Some(writer()), body(Some(floors(&[(ORIGIN_A, 10)])), None))
                .await;
            assert_eq!(status, StatusCode::OK);
            assert!(response.ack.is_none() && response.errors.is_none());
            assert_eq!(rig.floors_dispatched(), 1);
            assert_eq!(rig.floors_held(), Some(1.0), "the floor is installed");

            let (_, response) = rig
                .sync(
                    Some(writer()),
                    body(None, Some(vec![origin_put(ORIGIN_A, "5", "k5")])),
                )
                .await;
            assert_eq!(acked(&response), Some("5"), "a skipped op is acked");
            assert!(!rig.holds("k5").await, "the op below the floor is skipped");
            assert_eq!(rig.journalled(), 0);
        }

        /// One request with floors and ops: the floors are read from the
        /// request itself, not from the sub-batches its ops are split into,
        /// and are raised before those ops run. An op of the origin below the
        /// floor is skipped; the request's other ops are applied.
        #[tokio::test]
        async fn an_http_request_carrying_floors_and_ops_raises_the_floors() {
            let rig = rig();
            let (status, response) = rig
                .sync(
                    Some(writer()),
                    body(
                        Some(floors(&[(ORIGIN_A, 10)])),
                        Some(vec![
                            origin_put(ORIGIN_A, "5", "below"),
                            origin_put(ORIGIN_B, "6", "other-origin"),
                            put_op("7", "no-origin", allowed_fields("x")),
                        ]),
                    ),
                )
                .await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(acked(&response), Some("7"));
            assert!(response.errors.is_none());
            assert_eq!(rig.floors_dispatched(), 1);
            assert_eq!(
                rig.floors_held(),
                Some(1.0),
                "the request's floors are raised"
            );
            assert!(
                !rig.holds("below").await,
                "the op below the floor is skipped"
            );
            assert!(rig.holds("other-origin").await);
            assert!(rig.holds("no-origin").await);
        }

        /// An anonymous caller has no scope: its floors are not dispatched and
        /// its ops are applied as today.
        #[tokio::test]
        async fn anonymous_http_floors_are_ignored() {
            let rig = rig();
            let (status, response) = rig
                .sync(
                    None,
                    body(
                        Some(floors(&[(ORIGIN_A, 10)])),
                        Some(vec![origin_put(ORIGIN_A, "5", "k5")]),
                    ),
                )
                .await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(acked(&response), Some("5"));
            assert_eq!(rig.floors_dispatched(), 0);
            assert_eq!(rig.floors_held(), Some(0.0));
            assert!(rig.holds("k5").await, "the op is applied");
        }

        /// A floors value that decodes empty — `{}`, a map whose every entry
        /// the decoder drops, or no map at all — is answered 200 and dispatches
        /// nothing; ops beside it are applied as without floors.
        #[tokio::test]
        async fn malformed_or_empty_http_floors_are_answered_200_and_dispatch_nothing() {
            let raws = [
                rmpv::Value::Map(Vec::new()),
                rmpv::Value::Map(vec![
                    (rmpv::Value::from("not-an-origin"), rmpv::Value::from(3)),
                    (
                        rmpv::Value::from(ORIGIN_A),
                        rmpv::Value::from("not-a-floor"),
                    ),
                ]),
                rmpv::Value::from("not-a-map"),
            ];
            for raw in raws {
                let rig = rig();
                let (status, response) = rig.sync(Some(writer()), raw_body(None, &raw)).await;
                assert_eq!(status, StatusCode::OK, "{raw}");
                assert!(response.ack.is_none() && response.errors.is_none(), "{raw}");

                let (status, response) = rig
                    .sync(
                        Some(writer()),
                        raw_body(Some(vec![origin_put(ORIGIN_A, "5", "k5")]), &raw),
                    )
                    .await;
                assert_eq!(status, StatusCode::OK, "{raw}");
                assert_eq!(acked(&response), Some("5"), "{raw}");
                assert!(rig.holds("k5").await, "{raw}");

                assert_eq!(rig.floors_dispatched(), 0, "{raw}: nothing dispatched");
                assert_eq!(rig.floors_held(), Some(0.0), "{raw}");
            }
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

        /// No log line of the `/sync` floors and replay scenarios names an
        /// origin, as hex or as bytes.
        #[tokio::test]
        async fn no_log_of_the_http_floors_scenarios_names_the_origin() {
            let capture = Capture::default();
            let writer_sink = capture.clone();
            let subscriber = tracing_subscriber::fmt()
                .with_max_level(tracing::Level::TRACE)
                .with_writer(move || writer_sink.clone())
                .finish();
            // While one dispatcher is registered, a callsite first hit on another
            // test thread takes its interest from that thread's default alone and
            // caches "never", so this capture would miss its events. A second live
            // dispatcher makes every registration ask each of them, this one too.
            let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
            let _guard = tracing::subscriber::set_default(subscriber);

            let rig = rig();
            let applied = origin_put(ORIGIN_A, "5", "k5");
            rig.sync(Some(writer()), body(None, Some(vec![applied.clone()])))
                .await;
            rig.sync(
                Some(writer()),
                body(Some(floors(&[(ORIGIN_A, 10), (ORIGIN_B, 2)])), None),
            )
            .await;
            rig.sync(
                Some(writer()),
                body(
                    Some(floors(&[(ORIGIN_A, 11)])),
                    Some(vec![applied, origin_put(ORIGIN_A, "11", "k11")]),
                ),
            )
            .await;
            rig.sync(None, body(Some(floors(&[(ORIGIN_B, 9)])), None))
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
