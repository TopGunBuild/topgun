//! Authentication handshake handler for WebSocket connections.
//!
//! Implements the `AUTH_REQUIRED` -> `AUTH` -> `AUTH_ACK`/`AUTH_FAIL` flow.
//! Uses a two-phase approach:
//!   - `send_auth_required`: sends on the raw server socket (`websocket::ServerSocket`) before split
//!   - `handle_auth`: sends via `mpsc::Sender<OutboundMessage>` after split

use std::sync::Arc;

use futures_util::SinkExt;
use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use serde::Deserialize;
use tokio::sync::mpsc;
use topgun_core::messages::{AuthFailData, AuthMessage, AuthRequiredMessage, Message};
use topgun_core::types::PrincipalKind;
use topgun_core::Principal;
use tracing::{debug, warn};

use super::auth_validator::{AuthValidationContext, AuthValidator};
use super::websocket::ServerSocket;
use super::AppState;
use crate::network::OutboundMessage;
use crate::storage::map_data_store::check_tenant;

/// Normalize a PEM string received from environment variables.
///
/// Docker and Kubernetes environment variables often encode newlines as the
/// two-character sequence `\n` (backslash + n) rather than real newline
/// characters. This function replaces those escaped sequences with actual
/// newlines so that PEM parsing succeeds.
pub(crate) fn normalize_pem(input: &str) -> String {
    input.replace("\\n", "\n")
}

/// Detect the JWT algorithm and construct the appropriate `DecodingKey`.
///
/// If the (normalized) secret starts with `"-----BEGIN"`, it is treated as an
/// RSA public key in PEM format and RS256 is selected. Otherwise the secret is
/// treated as an HMAC shared secret and HS256 is selected.
///
/// Returns `Err` only when the input looks like PEM but cannot be parsed.
pub(crate) fn decode_jwt_key(secret: &str) -> Result<(Algorithm, DecodingKey), String> {
    let normalized = normalize_pem(secret);
    if normalized.starts_with("-----BEGIN") {
        let key = DecodingKey::from_rsa_pem(normalized.as_bytes())
            .map_err(|e| format!("failed to parse RSA PEM key: {e}"))?;
        Ok((Algorithm::RS256, key))
    } else {
        Ok((
            Algorithm::HS256,
            DecodingKey::from_secret(secret.as_bytes()),
        ))
    }
}

/// Applies optional issuer/audience validation to a JWT `Validation`.
///
/// When `issuer`/`audience` are configured (operator sets `TOPGUN_JWT_ISSUER` /
/// `TOPGUN_JWT_AUDIENCE`), the request path enforces them — closing the gap where
/// a token minted by a different issuer or for a different audience was accepted
/// whenever `jwt_secret` was pointed at a shared `IdP` key. When unset, the prior
/// behavior (no `iss`/`aud` check) is preserved so TopGun-minted tokens keep
/// working. `exp` enforcement (the default required claim) is untouched.
pub(crate) fn apply_iss_aud_validation(
    validation: &mut Validation,
    issuer: Option<&str>,
    audience: Option<&str>,
) {
    // Build the required-spec-claims set so any enforced claim must be PRESENT,
    // not merely consistent-if-present. jsonwebtoken lists only `exp` by default,
    // so without this a token omitting `aud`/`iss` would slip past an enforced
    // check. `exp` is always kept (token-expiry enforcement).
    let mut required: Vec<&str> = vec!["exp"];

    if let Some(aud) = audience {
        validation.set_audience(&[aud]);
        validation.validate_aud = true;
        required.push("aud");
    } else {
        // No configured audience: keep audience validation off (TopGun tokens
        // carry no `aud`). jsonwebtoken would otherwise reject a missing `aud`.
        validation.validate_aud = false;
    }
    if let Some(iss) = issuer {
        validation.set_issuer(&[iss]);
        required.push("iss");
    }

    if required.len() > 1 {
        validation.set_required_spec_claims(&required);
    }
}

/// The reason a token did not decode, safe to log and to send.
///
/// The token's header is parsed before its signature is checked, and an unknown
/// `alg` is echoed in the error as it was sent. Escaped and cut, it can neither
/// start a log line of its own nor flood the log.
pub(crate) fn decode_error_reason(err: &jsonwebtoken::errors::Error) -> String {
    err.to_string().escape_debug().take(200).collect()
}

/// Errors that can occur during authentication.
#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    /// JWT token is invalid, expired, or has missing claims.
    #[error("authentication failed: {reason}")]
    InvalidToken { reason: String },
    /// Failed to send a message on the outbound channel.
    #[error("failed to send auth response: {0}")]
    SendFailed(#[from] mpsc::error::SendError<OutboundMessage>),
    /// Serialization error when encoding auth messages.
    #[error("serialization error: {0}")]
    Serialization(#[from] rmp_serde::encode::Error),
}

/// `AUTH_FAIL.code` for a token whose `exp` (plus the leeway) has passed, at the
/// handshake, on an in-band refresh, or when a live socket reaches its deadline
/// (`TG-AUTH-001`). It is not a WebSocket close code.
pub const AUTH_FAIL_TOKEN_EXPIRED: u32 = 4401;

/// `AUTH_FAIL.code` for an in-band refresh whose token verifies but names another
/// principal than the connection's (`TG-AUTH-001`).
pub const AUTH_FAIL_PRINCIPAL_CHANGED: u32 = 4409;

/// Why a client token was refused. `expired` is set when the token's signature
/// verified and its `exp` plus the leeway has passed; once it has expired its
/// other claims are not checked. It lets the client tell "fetch a fresh token"
/// apart from every other refusal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TokenRefusal {
    pub(crate) reason: String,
    pub(crate) expired: bool,
}

impl From<String> for TokenRefusal {
    fn from(reason: String) -> Self {
        Self {
            reason,
            expired: false,
        }
    }
}

/// JWT claims extracted from the authentication token.
///
/// Uses the standard `sub` (subject) claim for user identification per RFC 7519.
#[derive(Debug, Deserialize)]
pub struct JwtClaims {
    /// User identifier -- standard JWT `sub` (subject) claim.
    #[serde(default)]
    pub sub: Option<String>,
    /// Roles assigned to this principal (e.g., `["admin"]`).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub roles: Option<Vec<String>>,
    /// Token expiry timestamp (seconds since Unix epoch). The `jsonwebtoken`
    /// crate validates `exp` from raw JSON even without a struct field, but
    /// making it explicit enables future use and ensures consistent serde
    /// behavior across all `Option<T>` fields.
    #[serde(default)]
    pub exp: Option<u64>,
}

/// Handles the authentication handshake for WebSocket connections.
///
/// JWT verification uses HS256 algorithm with the configured secret.
pub struct AuthHandler {
    jwt_secret: String,
    /// Optional custom post-JWT-verification validator.
    /// `None` means accept all valid JWTs (default behavior).
    auth_validator: Option<Arc<dyn AuthValidator>>,
    /// Expected JWT issuer; `None` disables issuer checking (default).
    issuer: Option<String>,
    /// Expected JWT audience; `None` disables audience checking (default).
    audience: Option<String>,
    /// Name of the JWT claim carrying the tenant; `None` keeps tenancy off.
    tenant_claim: Option<String>,
    /// Name of the JWT claim that marks a guest token; `None` makes every
    /// token a user's.
    guest_claim: Option<String>,
}

impl AuthHandler {
    /// Create a new `AuthHandler` with the given JWT secret and optional validator.
    /// Issuer/audience validation are disabled until set via
    /// [`AuthHandler::with_issuer_audience`].
    #[must_use]
    pub fn new(jwt_secret: String, auth_validator: Option<Arc<dyn AuthValidator>>) -> Self {
        Self {
            jwt_secret,
            auth_validator,
            issuer: None,
            audience: None,
            tenant_claim: None,
            guest_claim: None,
        }
    }

    /// Builds the handler from the server's configured token rules (secret,
    /// validator, iss/aud, tenant claim, guest claim), so the WebSocket handshake and HTTP
    /// `/sync` are built from one place and cannot drift apart.
    #[must_use]
    pub(crate) fn from_state(jwt_secret: &str, state: &AppState) -> Self {
        Self::new(jwt_secret.to_owned(), state.auth_validator.clone())
            .with_issuer_audience(
                state.config.jwt_issuer.clone(),
                state.config.jwt_audience.clone(),
            )
            .with_tenant_claim(state.config.tenant_claim.clone())
            .with_guest_claim(state.config.guest_claim.clone())
    }

    /// Enables request-path issuer/audience validation (audit F7). Each is
    /// independently optional; `None` leaves that check disabled.
    #[must_use]
    pub fn with_issuer_audience(
        mut self,
        issuer: Option<String>,
        audience: Option<String>,
    ) -> Self {
        self.issuer = issuer;
        self.audience = audience;
        self
    }

    /// Turns tenancy on (`Some(claim)`): every token must then carry a valid
    /// tenant in that top-level claim. `None` keeps it off.
    #[must_use]
    pub fn with_tenant_claim(mut self, tenant_claim: Option<String>) -> Self {
        self.tenant_claim = tenant_claim;
        self
    }

    /// Turns guest principals on (`Some(claim)`): a token whose top-level
    /// `claim` is `true` names a guest, one where it is absent or `false` a
    /// user, and any other value is refused. `None` keeps every token a user's.
    #[must_use]
    pub fn with_guest_claim(mut self, guest_claim: Option<String>) -> Self {
        self.guest_claim = guest_claim;
        self
    }

    /// Send `AUTH_REQUIRED` message to the client.
    ///
    /// Called immediately on WebSocket connect, BEFORE the socket is split,
    /// so it takes the raw axum `WebSocket` directly. Serializes the message
    /// via `rmp_serde::to_vec_named()` and sends as a binary frame.
    ///
    /// # Errors
    ///
    /// Returns an error if serialization or WebSocket send fails.
    pub async fn send_auth_required(&self, socket: &mut ServerSocket) -> Result<(), anyhow::Error> {
        let msg = Message::AuthRequired(AuthRequiredMessage {});
        let bytes = rmp_serde::to_vec_named(&msg)?;
        socket
            .send(tokio_tungstenite::tungstenite::Message::Binary(
                bytes.into(),
            ))
            .await
            .map_err(|e| anyhow::anyhow!("failed to send AUTH_REQUIRED: {e}"))?;
        debug!("sent AUTH_REQUIRED to client");
        Ok(())
    }

    /// Process an incoming AUTH message.
    ///
    /// Returns the principal and the token's `exp` on success so the caller can
    /// update `ConnectionMetadata`, send `AUTH_ACK` with the user's identity and
    /// hold the connection's expiry deadline.
    ///
    /// On failure, sends exactly one `AUTH_FAIL` via the outbound channel and
    /// returns `Err(AuthError)`. The caller should close the connection. A token
    /// whose signature verified and whose `exp` has passed gets `code` 4401, so
    /// a client whose clock is behind the server's learns to fetch a fresh token.
    ///
    /// The `leeway` parameter specifies the clock skew tolerance in seconds.
    /// Tokens expired within this window are still accepted to handle clock
    /// drift between clients and the server.
    ///
    /// When `insecure_forward_auth_errors` is `false` (the default), the
    /// `AUTH_FAIL` message sent to the client contains only a generic
    /// "Authentication failed" string. Detailed reasons are always logged at
    /// `warn` level regardless of this flag.
    ///
    /// # Errors
    ///
    /// Returns `AuthError::InvalidToken` if the token is refused (see
    /// [`AuthHandler::verify_token`]).
    /// Returns `AuthError::SendFailed` if the outbound channel is closed.
    /// Returns `AuthError::Serialization` if message encoding fails.
    pub async fn handle_auth(
        &self,
        auth_msg: &AuthMessage,
        tx: &mpsc::Sender<OutboundMessage>,
        leeway: u64,
        insecure_forward_auth_errors: bool,
    ) -> Result<(Principal, u64), AuthError> {
        let TokenRefusal { reason, expired } =
            match self.verify_token_with_expiry(&auth_msg.token, leeway).await {
                Ok(verified) => return Ok(verified),
                Err(refusal) => refusal,
            };
        warn!(reason = %reason, "client authentication failed");
        let client_error = if insecure_forward_auth_errors {
            reason.clone()
        } else {
            "Authentication failed".to_string()
        };
        let fail_msg = Message::AuthFail(AuthFailData {
            error: Some(client_error),
            code: expired.then_some(AUTH_FAIL_TOKEN_EXPIRED),
        });
        let bytes = rmp_serde::to_vec_named(&fail_msg)?;
        tx.send(OutboundMessage::Binary(bytes)).await?;

        // No Close frame sent here: the caller (ws_handler) breaks out of the
        // message loop on Err(AuthError::InvalidToken), dropping the sender half
        // of the mpsc channel. This causes the writer task to shut down and close
        // the socket, giving the client time to process AUTH_FAIL first.
        Err(AuthError::InvalidToken { reason })
    }

    /// The whole client token path: signature and key, iss/aud, `exp` with
    /// `leeway`, claims to `Principal`, the tenant check, the guest and
    /// `tg_link` checks, then the custom validator. The WebSocket handshake and HTTP `/sync` both admit through
    /// this one function, so neither can admit a token the other refuses.
    ///
    /// # Errors
    ///
    /// Returns the reason the token is refused: the key cannot be parsed, the
    /// JWT does not verify, `sub` is missing, the tenant claim is missing or
    /// invalid while tenancy is on, the guest claim is not a boolean while
    /// guest principals are on, `tg_link` is present and not a string, or the
    /// custom validator refuses it.
    pub(crate) async fn verify_token(&self, token: &str, leeway: u64) -> Result<Principal, String> {
        self.verify_token_with_expiry(token, leeway)
            .await
            .map(|(principal, _)| principal)
            .map_err(|refusal| refusal.reason)
    }

    /// [`verify_token`](Self::verify_token), also returning the token's `exp`
    /// (seconds since the epoch) and telling an expired token apart from every
    /// other refusal.
    ///
    /// # Errors
    ///
    /// As [`verify_token`](Self::verify_token); `expired` is set when the
    /// signature verified and `exp` plus `leeway` has passed; `nbf`, `iss`,
    /// `aud` and the server's own claim checks do not run on such a token.
    pub(crate) async fn verify_token_with_expiry(
        &self,
        token: &str,
        leeway: u64,
    ) -> Result<(Principal, u64), TokenRefusal> {
        let (algorithm, key) = decode_jwt_key(&self.jwt_secret)?;
        let mut validation = Validation::new(algorithm);
        // Apply optional issuer/audience checks (off unless configured). Do NOT
        // clear required_spec_claims: the jsonwebtoken crate defaults to requiring
        // `exp`, which enforces token expiry validation.
        apply_iss_aud_validation(
            &mut validation,
            self.issuer.as_deref(),
            self.audience.as_deref(),
        );
        validation.leeway = leeway;

        let raw_claims = jsonwebtoken::decode::<serde_json::Value>(token, &key, &validation)
            .map_err(|e| TokenRefusal {
                expired: matches!(e.kind(), jsonwebtoken::errors::ErrorKind::ExpiredSignature),
                reason: decode_error_reason(&e),
            })?
            .claims;
        // The decode above requires `exp` and parses it as an unsigned integer,
        // so this refuses nothing it admitted; it only keeps a deadline from
        // ever being read as absent.
        let exp = raw_claims["exp"]
            .as_u64()
            .ok_or_else(|| "missing or non-integer exp claim in JWT".to_string())?;

        // Anonymous identity is not permitted; callers must always provide `sub`.
        let user_id = raw_claims["sub"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| "missing sub claim in JWT".to_string())?;

        let roles: Vec<String> = raw_claims["roles"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();

        // With tenancy off the claim is never read, whatever the token carries.
        // With it on, the check runs before the custom validator, so a validator
        // never sees an invalid tenant.
        let tenant = match self.tenant_claim.as_deref() {
            None => None,
            Some(claim) => Some(
                raw_claims
                    .get(claim)
                    .and_then(serde_json::Value::as_str)
                    .filter(|t| check_tenant(t).is_ok())
                    .map(str::to_owned)
                    .ok_or_else(|| format!("missing or invalid tenant claim `{claim}` in JWT"))?,
            ),
        };

        // Like the tenant, both run before the custom validator, so a validator
        // never sees an invalid guest claim or `tg_link`.
        let kind = match self.guest_claim.as_deref() {
            None => PrincipalKind::User,
            Some(claim) => match raw_claims.get(claim) {
                None | Some(serde_json::Value::Bool(false)) => PrincipalKind::User,
                Some(serde_json::Value::Bool(true)) => PrincipalKind::Guest,
                Some(_) => return Err(format!("invalid guest claim `{claim}` in JWT").into()),
            },
        };
        // `tg_link` is reserved for linking a guest to the user it becomes, and
        // is checked whether or not guests are on, so that tokens minted today
        // cannot mean something else once it is honoured. Nothing reads it yet.
        match raw_claims.get("tg_link") {
            None => {}
            Some(serde_json::Value::String(_)) => {
                debug!(user_id = %user_id, "tg_link claim ignored: it is reserved");
            }
            Some(_) => return Err("invalid tg_link claim in JWT".to_string().into()),
        }

        if let Some(ref validator) = self.auth_validator {
            let ctx = AuthValidationContext {
                user_id: user_id.clone(),
                roles: roles.clone(),
                raw_claims,
            };
            validator.validate(&ctx).await?;
        }

        debug!(user_id = %user_id, ?roles, ?kind, "JWT verified successfully");

        Ok((
            Principal {
                id: user_id,
                roles,
                tenant,
                kind,
            },
            exp,
        ))
    }
}

#[cfg(test)]
#[allow(clippy::cast_sign_loss)]
mod tests {
    use super::*;
    use jsonwebtoken::{EncodingKey, Header};
    use serde::Serialize;
    use std::time::{SystemTime, UNIX_EPOCH};
    use tokio::sync::mpsc;
    use topgun_core::messages::AuthMessage;

    const TEST_SECRET: &str = "test-unit-secret";

    /// Minimal claims struct for building test tokens.
    #[derive(Serialize)]
    struct TestClaims {
        sub: Option<String>,
        exp: u64,
    }

    /// Encode a token with the given claims using HS256 and the test secret.
    fn make_token(sub: Option<&str>, exp_offset_secs: i64) -> String {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock should be after epoch")
            .as_secs();
        // Cast carefully: if offset is negative the result saturates to 0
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

    /// Create an `AuthHandler` and a channel pair for testing.
    fn setup() -> (
        AuthHandler,
        mpsc::Sender<OutboundMessage>,
        mpsc::Receiver<OutboundMessage>,
    ) {
        let handler = AuthHandler::new(TEST_SECRET.to_owned(), None);
        let (tx, rx) = mpsc::channel(8);
        (handler, tx, rx)
    }

    // AC2: valid token (exp 1 hour from now) is accepted
    #[tokio::test]
    async fn valid_token_accepted() {
        let (handler, tx, _rx) = setup();
        let token = make_token(Some("user-1"), 3600);
        let auth_msg = AuthMessage {
            token,
            protocol_version: None,
            device_token: None,
        };
        let result = handler.handle_auth(&auth_msg, &tx, 60, false).await;
        assert!(result.is_ok(), "expected Ok, got {result:?}");
        let (principal, _) = result.unwrap();
        assert_eq!(principal.id, "user-1");
    }

    // AC1: token expired 1 hour ago is rejected
    #[tokio::test]
    async fn expired_token_rejected() {
        let (handler, tx, mut rx) = setup();
        let token = make_token(Some("user-1"), -3600);
        let auth_msg = AuthMessage {
            token,
            protocol_version: None,
            device_token: None,
        };
        let result = handler.handle_auth(&auth_msg, &tx, 60, false).await;
        assert!(result.is_err(), "expected Err for expired token");
        assert_eq!(
            auth_fail_code(&mut rx),
            Some(AUTH_FAIL_TOKEN_EXPIRED),
            "an expired token is refused with code 4401"
        );
        // Any other refusal carries no code: a token signed with another key.
        let other = AuthHandler::new("another-secret".to_owned(), None);
        let auth_msg = AuthMessage {
            token: make_token(Some("user-1"), 3600),
            protocol_version: None,
            device_token: None,
        };
        assert!(other.handle_auth(&auth_msg, &tx, 60, false).await.is_err());
        assert_eq!(auth_fail_code(&mut rx), None, "a bad signature has no code");
    }

    /// Decodes the one queued `AUTH_FAIL` and returns its `code`.
    fn auth_fail_code(rx: &mut mpsc::Receiver<OutboundMessage>) -> Option<u32> {
        let Ok(OutboundMessage::Binary(bytes)) = rx.try_recv() else {
            panic!("AUTH_FAIL should be sent when the token is refused");
        };
        match rmp_serde::from_slice::<Message>(&bytes) {
            Ok(Message::AuthFail(fail)) => fail.code,
            other => panic!("expected AUTH_FAIL, got {other:?}"),
        }
    }

    // AC3: token expired 30 seconds ago is accepted when leeway is 60s
    #[tokio::test]
    async fn token_within_leeway_accepted() {
        let (handler, tx, _rx) = setup();
        let token = make_token(Some("user-1"), -30);
        let auth_msg = AuthMessage {
            token,
            protocol_version: None,
            device_token: None,
        };
        let result = handler.handle_auth(&auth_msg, &tx, 60, false).await;
        assert!(
            result.is_ok(),
            "token 30s expired should be accepted within 60s leeway, got {result:?}"
        );
    }

    // AC4: token expired 90 seconds ago is rejected when leeway is 60s
    #[tokio::test]
    async fn token_beyond_leeway_rejected() {
        let (handler, tx, mut rx) = setup();
        let token = make_token(Some("user-1"), -90);
        let auth_msg = AuthMessage {
            token,
            protocol_version: None,
            device_token: None,
        };
        let result = handler.handle_auth(&auth_msg, &tx, 60, false).await;
        assert!(
            result.is_err(),
            "token 90s expired should be rejected with 60s leeway"
        );
        assert!(
            rx.try_recv().is_ok(),
            "AUTH_FAIL should be sent when token is beyond leeway"
        );
    }

    // AC8 + AC12: token with valid signature but no sub is rejected and AUTH_FAIL is sent
    #[tokio::test]
    async fn missing_sub_rejected_with_auth_fail() {
        let (handler, tx, mut rx) = setup();
        let token = make_token(None, 3600);
        let auth_msg = AuthMessage {
            token,
            protocol_version: None,
            device_token: None,
        };
        let result = handler.handle_auth(&auth_msg, &tx, 60, false).await;
        assert!(result.is_err(), "expected Err when sub is missing");
        match result.unwrap_err() {
            AuthError::InvalidToken { reason } => {
                assert!(
                    reason.contains("sub"),
                    "error reason should mention 'sub', got: {reason}"
                );
            }
            e => panic!("expected InvalidToken, got {e:?}"),
        }
        // AC12: AUTH_FAIL must be sent before returning the error
        assert!(
            rx.try_recv().is_ok(),
            "AUTH_FAIL should be sent when sub claim is missing"
        );
    }

    // RSA 2048-bit test key pair (PKCS#8 PEM, generated for testing only).
    // Private key used to sign tokens; public key embedded in AuthHandler.
    const TEST_RSA_PRIVATE_PEM: &str = "-----BEGIN PRIVATE KEY-----
MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQCsOcDOoBAsEl9w
osjKuwm0TVX9wF0kWhOwSeHmGPn01o5ngBHfWeJ7a8CXE7U5rPsvIxIvjQvLiKsg
jyattjkaHsIGn+X1/vqsv7ETIKTSN4VBiPiVLmtl08vFGy2mp9FTNlbnkSh8JcK9
u2VqqOpKgZ2gt4MvZaLYnlD93POA3K0Aho4WtzQvg+hIseK2VKXlXVrUhhoac6yC
vsi/QjKjA+VUpu/IEZxXxDXpkqflX1uYzm1EFSPBlS+sDjprnOwc2ZUy1Dqd6q2y
zoIqgYh9uoRIbsEsLnBP1wr8Q5Zb/k0nKk8JfdO7jLndNY+NQmt8j8N89Z46/3eY
0q4RpskJAgMBAAECggEAEioFK8W17vABIOAKTVdsrpd5eknPiQX3DaC9Modv1WLL
oh7fw663NE0pAsYRVwPnehE42csGc3D2m3h9m9ScMSUNUaWLm2ZJCe8tvdazi3hP
lZncnd9HdHXiB+fV6L3KVfxlLgchPfa9k0UwbQ9jpngFJ+4y58zQYAhSgnPLOsve
40r6JFEkpGmU/zjcmztAL08DqVNoG/Ayyf1fGHTsTZ41h/bjHpGqR/umUDKD3mUu
nHKnH7KSdZGhd664gkxU15djQ3fvo8MKfycjHJJIB08loRjssF1cM2YucgUUBKGb
20pZNhI08/u+P1qY/RA2mgMXufuOQl3fR6v7sj4AAQKBgQDqfhNJ3aprU5aZt8Cj
TD64rrlJwaGd+KH3So8R7RqHaLDZ0tnuTo1Qd5Ug/Nj3+/YoV3SsBXHTz2vEySqE
6TtZC3BIX8fgOBS/NKkEutLxIWJA2Rvb9Z7TuvoqNrRz4C//Ov+da8ejAm145BEt
nICmJZAgTBWAIg2NIylJqgRF6QKBgQC8BaP0P747BhEbRvKWX7h3fTBmsNpbkFOI
Zc9grdukBclyY7YTpJlNS9DsMIvoLKGbfb+MarkoiIdhD1OzsZv6CKl9m4W4L896
Q2tVAKrdhicxDjEzF1+9JV3+sLAYpHyCL34VJ/SYykgPYISqi6zk9gwEfANeLKTR
XYpz4MHWIQKBgQCetrLLfjNI7YyzgoHqhUK2sdxLpbmEOLM3s8lecsNP/3YkGOjU
uWpAmo/fggRA5NNZvsgDXrQKjwv8Z8RVrZ8zx+A5vEqG4q54NGZqAyGff98G0Wxf
1sGnwZhtVhWRkJ4r/Hziyf6XwJ7kAkn2O0WAL1B768NptKLDcpcRevflcQKBgAwA
8C6vwx1RjdYH+YTQJ565R1XHBKnD1RFoLo0ljFg0Zl//LaijYYYlyPjLQKNZ9hdP
N+NnDNshnEL+D4HxXNvhobB7NVZE9yH/G+MZX880uVvQZCO24k3ZDN8tuJBaL/i/
v3TqUBtRDrismMuqjycu7iV7JVvlzb/wEN7FApsBAoGANHsJS78Hxl1yY7ABixpu
nRD/SytM0demZdDwwB4SEeBpWQxhrYDVkikJa0ZOLmmOpuZwk9Tfc8z7Kd6qSJX2
CHBa2gUH4KdtTxyw4E0nlwt4EO50DLl7fFYm9h5V/tZnO5IlSzZ3mMj0DlFuw9bG
Wto2YWk79zlL0d+wF6HV47I=
-----END PRIVATE KEY-----";

    const TEST_RSA_PUBLIC_PEM: &str = "-----BEGIN PUBLIC KEY-----
MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEArDnAzqAQLBJfcKLIyrsJ
tE1V/cBdJFoTsEnh5hj59NaOZ4AR31nie2vAlxO1Oaz7LyMSL40Ly4irII8mrbY5
Gh7CBp/l9f76rL+xEyCk0jeFQYj4lS5rZdPLxRstpqfRUzZW55EofCXCvbtlaqjq
SoGdoLeDL2Wi2J5Q/dzzgNytAIaOFrc0L4PoSLHitlSl5V1a1IYaGnOsgr7Iv0Iy
owPlVKbvyBGcV8Q16ZKn5V9bmM5tRBUjwZUvrA46a5zsHNmVMtQ6neqtss6CKoGI
fbqESG7BLC5wT9cK/EOWW/5NJypPCX3Tu4y53TWPjUJrfI/DfPWeOv93mNKuEabJ
CQIDAQAB
-----END PUBLIC KEY-----";

    // The second key pair's public key is used to verify that a token signed
    // with a different private key is rejected (public key mismatch).
    const TEST_RSA2_PUBLIC_PEM: &str = "-----BEGIN PUBLIC KEY-----
MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAmXiX6Of50UhWPdO79155
Ei+LinQ4GguJR/y7FFqNis68HcP0ef3d+RX0ieRap5HG/FRLG+3RKReQMUBVDP9L
FhLEBs/3oN+iZUnEAbsheDGGmuGqCO/W3+xQXK9jZC/q/bHwHptTwRi9/MJbyzV7
47wkpuI11oLq/Di+9Dt/W7Xlfe7aJYfRnVmXghpPvlRkrgY5RoQUxJMj5x6NwTYq
keIc62PCIfvk01JBzFY6X5yl2FgQ4URMoBG66mLlqgXnaIsECz7ARxZbvrxOIZQ5
S+E8Clz7nFHjuIFziI1HGkT8XNRyGEudRCjOCYCH/6iuFW1ViWGlxJkw7TjHp1lB
RQIDAQAB
-----END PUBLIC KEY-----";

    /// Encode a token with RS256 using the given RSA private key PEM.
    fn make_rs256_token(sub: &str, exp_offset_secs: i64, private_pem: &str) -> String {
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
            sub: Some(sub.to_owned()),
            exp,
        };
        let encoding_key = EncodingKey::from_rsa_pem(private_pem.as_bytes())
            .expect("test RSA private key should be valid PEM");
        jsonwebtoken::encode(&Header::new(Algorithm::RS256), &claims, &encoding_key)
            .expect("RS256 token encoding should not fail")
    }

    // RS256 token signed with TEST_RSA_PRIVATE_PEM is accepted when the handler
    // is configured with the corresponding TEST_RSA_PUBLIC_PEM.
    #[tokio::test]
    async fn rs256_valid_token_accepted() {
        let token = make_rs256_token("rs-user-1", 3600, TEST_RSA_PRIVATE_PEM);
        let handler = AuthHandler::new(TEST_RSA_PUBLIC_PEM.to_owned(), None);
        let (tx, _rx) = mpsc::channel(8);
        let auth_msg = AuthMessage {
            token,
            protocol_version: None,
            device_token: None,
        };
        let result = handler.handle_auth(&auth_msg, &tx, 60, false).await;
        assert!(
            result.is_ok(),
            "RS256 token with matching public key should be accepted, got {result:?}"
        );
        assert_eq!(result.unwrap().0.id, "rs-user-1");
    }

    // RS256 token signed with TEST_RSA_PRIVATE_PEM is rejected when the handler
    // is configured with a different public key (TEST_RSA2_PUBLIC_PEM).
    #[tokio::test]
    async fn rs256_invalid_signature_rejected() {
        let token = make_rs256_token("rs-user-2", 3600, TEST_RSA_PRIVATE_PEM);
        // Use the second key pair's public key — signature will not match.
        let handler = AuthHandler::new(TEST_RSA2_PUBLIC_PEM.to_owned(), None);
        let (tx, mut rx) = mpsc::channel(8);
        let auth_msg = AuthMessage {
            token,
            protocol_version: None,
            device_token: None,
        };
        let result = handler.handle_auth(&auth_msg, &tx, 60, false).await;
        assert!(
            result.is_err(),
            "RS256 token with wrong public key should be rejected"
        );
        assert!(
            rx.try_recv().is_ok(),
            "AUTH_FAIL should be sent on rejection"
        );
    }

    // decode_jwt_key selects RS256 for PEM input.
    #[test]
    fn pem_key_detected_as_rsa() {
        let result = decode_jwt_key(TEST_RSA_PUBLIC_PEM);
        assert!(result.is_ok(), "valid PEM should parse without error");
        let (algo, _key) = result.unwrap();
        assert_eq!(
            algo,
            Algorithm::RS256,
            "PEM key should be detected as RS256"
        );
    }

    // decode_jwt_key selects HS256 for plain string input.
    #[test]
    fn non_pem_key_detected_as_hmac() {
        let result = decode_jwt_key("my-secret");
        assert!(result.is_ok(), "plain secret should always succeed");
        let (algo, _key) = result.unwrap();
        assert_eq!(
            algo,
            Algorithm::HS256,
            "plain string should be detected as HS256"
        );
    }

    // Default mode: AUTH_FAIL error field contains generic message for expired token.
    #[tokio::test]
    async fn opaque_mode_generic_error_on_expired_token() {
        let (handler, tx, mut rx) = setup();
        let token = make_token(Some("user-1"), -3600);
        let auth_msg = AuthMessage {
            token,
            protocol_version: None,
            device_token: None,
        };
        let _ = handler.handle_auth(&auth_msg, &tx, 60, false).await;
        let msg = rx.try_recv().expect("AUTH_FAIL should be sent");
        let OutboundMessage::Binary(bytes) = msg else {
            panic!("expected Binary message");
        };
        let tg_msg: topgun_core::messages::Message =
            rmp_serde::from_slice(&bytes).expect("should deserialize");
        if let topgun_core::messages::Message::AuthFail(data) = tg_msg {
            let error_text = data.error.expect("error field should be Some");
            assert_eq!(
                error_text, "Authentication failed",
                "opaque mode should return generic message"
            );
        } else {
            panic!("expected AuthFail message");
        }
    }

    // Insecure mode: AUTH_FAIL error field contains detailed message for expired token.
    #[tokio::test]
    async fn insecure_mode_detailed_error_on_expired_token() {
        let (handler, tx, mut rx) = setup();
        let token = make_token(Some("user-1"), -3600);
        let auth_msg = AuthMessage {
            token,
            protocol_version: None,
            device_token: None,
        };
        let _ = handler.handle_auth(&auth_msg, &tx, 60, true).await;
        let msg = rx.try_recv().expect("AUTH_FAIL should be sent");
        let OutboundMessage::Binary(bytes) = msg else {
            panic!("expected Binary message");
        };
        let tg_msg: topgun_core::messages::Message =
            rmp_serde::from_slice(&bytes).expect("should deserialize");
        if let topgun_core::messages::Message::AuthFail(data) = tg_msg {
            let error_text = data.error.expect("error field should be Some");
            assert_ne!(
                error_text, "Authentication failed",
                "insecure mode should return detailed message"
            );
        } else {
            panic!("expected AuthFail message");
        }
    }

    // Default mode: AUTH_FAIL contains generic message when sub claim is missing.
    #[tokio::test]
    async fn opaque_mode_generic_error_on_missing_sub() {
        let (handler, tx, mut rx) = setup();
        let token = make_token(None, 3600);
        let auth_msg = AuthMessage {
            token,
            protocol_version: None,
            device_token: None,
        };
        let _ = handler.handle_auth(&auth_msg, &tx, 60, false).await;
        let msg = rx.try_recv().expect("AUTH_FAIL should be sent");
        let OutboundMessage::Binary(bytes) = msg else {
            panic!("expected Binary message");
        };
        let tg_msg: topgun_core::messages::Message =
            rmp_serde::from_slice(&bytes).expect("should deserialize");
        if let topgun_core::messages::Message::AuthFail(data) = tg_msg {
            let error_text = data.error.expect("error field should be Some");
            assert_eq!(
                error_text, "Authentication failed",
                "opaque mode should return generic message for missing sub"
            );
        } else {
            panic!("expected AuthFail message");
        }
    }

    // ── F7: request-path issuer/audience validation ──────────────────────────

    /// Claims carrying optional `aud`/`iss` for iss/aud validation tests.
    #[derive(Serialize)]
    struct ClaimsAudIss {
        sub: String,
        exp: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        aud: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        iss: Option<String>,
    }

    fn make_token_aud_iss(sub: &str, aud: Option<&str>, iss: Option<&str>) -> String {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let claims = ClaimsAudIss {
            sub: sub.to_owned(),
            exp: now + 3600,
            aud: aud.map(str::to_owned),
            iss: iss.map(str::to_owned),
        };
        jsonwebtoken::encode(
            &Header::default(),
            &claims,
            &EncodingKey::from_secret(TEST_SECRET.as_bytes()),
        )
        .unwrap()
    }

    async fn run_auth(handler: &AuthHandler, token: String) -> Result<Principal, AuthError> {
        let (tx, _rx) = mpsc::channel(8);
        let auth_msg = AuthMessage {
            token,
            protocol_version: None,
            device_token: None,
        };
        handler
            .handle_auth(&auth_msg, &tx, 60, false)
            .await
            .map(|(principal, _)| principal)
    }

    /// The handshake logs the refusal of a token nobody signed as one bounded
    /// line; the refresh on an open connection logs the same reason.
    #[tokio::test]
    async fn an_unsigned_token_cannot_write_its_own_log_line() {
        use super::refusal_log::{forged_token, LogCapture};

        let (handler, _tx, _rx) = setup();
        let log = LogCapture::start(tracing::Level::WARN);
        assert!(run_auth(&handler, forged_token()).await.is_err());
        let line = log.one_line_for_the_forged_token("handshake");
        assert!(line.contains("WARN"), "{line:?}");

        let refusal = handler
            .verify_token_with_expiry(&forged_token(), 60)
            .await
            .expect_err("an unsigned token is refused");
        assert!(
            !refusal.reason.contains(char::is_control),
            "{:?}",
            refusal.reason
        );
        assert!(refusal.reason.chars().count() <= 200);
    }

    // Configured audience accepts a matching `aud`.
    #[tokio::test]
    async fn aud_configured_accepts_matching() {
        let handler = AuthHandler::new(TEST_SECRET.to_owned(), None)
            .with_issuer_audience(None, Some("topgun".to_string()));
        let token = make_token_aud_iss("u1", Some("topgun"), None);
        assert!(run_auth(&handler, token).await.is_ok());
    }

    // F7 core: configured audience rejects a token minted for a different audience.
    #[tokio::test]
    async fn aud_configured_rejects_wrong_audience() {
        let handler = AuthHandler::new(TEST_SECRET.to_owned(), None)
            .with_issuer_audience(None, Some("topgun".to_string()));
        let token = make_token_aud_iss("u1", Some("some-other-app"), None);
        assert!(
            run_auth(&handler, token).await.is_err(),
            "token for a different audience must be rejected when aud is enforced"
        );
    }

    // F7: configured audience rejects a token with no `aud` claim at all.
    #[tokio::test]
    async fn aud_configured_rejects_missing_audience() {
        let handler = AuthHandler::new(TEST_SECRET.to_owned(), None)
            .with_issuer_audience(None, Some("topgun".to_string()));
        let token = make_token_aud_iss("u1", None, None);
        assert!(run_auth(&handler, token).await.is_err());
    }

    // F7: configured issuer rejects a token from a different issuer.
    #[tokio::test]
    async fn iss_configured_rejects_wrong_issuer() {
        let handler = AuthHandler::new(TEST_SECRET.to_owned(), None)
            .with_issuer_audience(Some("https://idp.example".to_string()), None);
        let token = make_token_aud_iss("u1", None, Some("https://evil.example"));
        assert!(
            run_auth(&handler, token).await.is_err(),
            "token from a different issuer must be rejected when iss is enforced"
        );
    }

    #[tokio::test]
    async fn iss_configured_accepts_matching_issuer() {
        let handler = AuthHandler::new(TEST_SECRET.to_owned(), None)
            .with_issuer_audience(Some("https://idp.example".to_string()), None);
        let token = make_token_aud_iss("u1", None, Some("https://idp.example"));
        assert!(run_auth(&handler, token).await.is_ok());
    }

    // F7: configured issuer rejects a token with no `iss` claim (claim must be
    // present when enforced — symmetric with the audience requirement).
    #[tokio::test]
    async fn iss_configured_rejects_missing_issuer() {
        let handler = AuthHandler::new(TEST_SECRET.to_owned(), None)
            .with_issuer_audience(Some("https://idp.example".to_string()), None);
        let token = make_token_aud_iss("u1", None, None);
        assert!(run_auth(&handler, token).await.is_err());
    }

    // F7 negative control / backward-compat: when neither iss nor aud is
    // configured, a token carrying ANY audience is still accepted (TopGun-minted
    // token model unchanged).
    #[tokio::test]
    async fn unconfigured_accepts_any_audience() {
        let handler = AuthHandler::new(TEST_SECRET.to_owned(), None);
        let token = make_token_aud_iss("u1", Some("whatever"), Some("whoever"));
        assert!(run_auth(&handler, token).await.is_ok());
    }

    // ── Tenant claim (tenancy on / off) ──────────────────────────────────────

    /// Runs one handshake and returns its result with every frame it sent.
    async fn handshake(
        handler: &AuthHandler,
        token: String,
    ) -> (Result<Principal, AuthError>, usize) {
        let (tx, mut rx) = mpsc::channel(8);
        let auth_msg = AuthMessage {
            token,
            protocol_version: None,
            device_token: None,
        };
        let result = handler
            .handle_auth(&auth_msg, &tx, 60, false)
            .await
            .map(|(principal, _)| principal);
        drop(tx);
        let mut frames = 0;
        while rx.recv().await.is_some() {
            frames += 1;
        }
        (result, frames)
    }

    #[tokio::test]
    async fn tenancy_on_refuses_every_invalid_tenant_before_the_validator() {
        use std::sync::atomic::Ordering;
        for (label, extra) in super::tenant_cases::refused() {
            let (validator, calls) = super::tenant_cases::counting_validator();
            let handler = AuthHandler::new(TEST_SECRET.to_owned(), Some(validator))
                .with_tenant_claim(Some(super::tenant_cases::CLAIM.to_string()));
            let token = super::tenant_cases::token(TEST_SECRET, &extra);
            let (result, frames) = handshake(&handler, token).await;
            assert!(
                matches!(result, Err(AuthError::InvalidToken { .. })),
                "{label}: expected InvalidToken, got {result:?}"
            );
            assert_eq!(frames, 1, "{label}: exactly one AUTH_FAIL");
            assert_eq!(
                calls.load(Ordering::SeqCst),
                0,
                "{label}: the validator never sees an invalid tenant"
            );
        }
    }

    #[tokio::test]
    async fn tenancy_on_admits_valid_tenants_into_the_principal() {
        use std::sync::atomic::Ordering;
        for tenant in super::tenant_cases::admitted() {
            let (validator, calls) = super::tenant_cases::counting_validator();
            let handler = AuthHandler::new(TEST_SECRET.to_owned(), Some(validator))
                .with_tenant_claim(Some(super::tenant_cases::CLAIM.to_string()));
            let extra = serde_json::json!({ super::tenant_cases::CLAIM: tenant });
            let token = super::tenant_cases::token(TEST_SECRET, &extra);
            let (result, frames) = handshake(&handler, token).await;
            let principal = result.unwrap_or_else(|e| panic!("{tenant}: refused: {e:?}"));
            assert_eq!(principal.tenant.as_deref(), Some(tenant.as_str()));
            assert_eq!(principal.id, "u1");
            assert_eq!(frames, 0, "{tenant}: nothing sent on success");
            assert_eq!(calls.load(Ordering::SeqCst), 1, "{tenant}: validator runs");
        }
    }

    // The claim name is a top-level key taken verbatim, never a dotted path.
    #[tokio::test]
    async fn tenancy_on_reads_a_namespaced_claim_verbatim() {
        let claim = "https://example.com/tenant";
        let handler = AuthHandler::new(TEST_SECRET.to_owned(), None)
            .with_tenant_claim(Some(claim.to_string()));
        let token = super::tenant_cases::token(TEST_SECRET, &serde_json::json!({ claim: "acme" }));
        let principal = run_auth(&handler, token).await.expect("admitted");
        assert_eq!(principal.tenant.as_deref(), Some("acme"));
    }

    #[tokio::test]
    async fn tenancy_off_never_reads_the_claim() {
        for extra in super::tenant_cases::ignored_when_off() {
            let handler = AuthHandler::new(TEST_SECRET.to_owned(), None);
            let token = super::tenant_cases::token(TEST_SECRET, &extra);
            let principal = run_auth(&handler, token)
                .await
                .unwrap_or_else(|e| panic!("{extra}: refused: {e:?}"));
            assert_eq!(principal.tenant, None, "{extra}");
        }
    }

    // ── Guest claim and the reserved `tg_link` ───────────────────────────────

    const GUEST_CLAIM: &str = "tg_guest";

    /// Runs one handshake through a counting validator; returns the result,
    /// the frames sent and the validator's calls.
    async fn guarded_handshake(
        guest_claim: Option<&str>,
        extra: &serde_json::Value,
    ) -> (Result<Principal, AuthError>, usize, usize) {
        use std::sync::atomic::Ordering;
        let (validator, calls) = super::tenant_cases::counting_validator();
        let handler = AuthHandler::new(TEST_SECRET.to_owned(), Some(validator))
            .with_guest_claim(guest_claim.map(str::to_string));
        let token = super::tenant_cases::token(TEST_SECRET, extra);
        let (result, frames) = handshake(&handler, token).await;
        (result, frames, calls.load(Ordering::SeqCst))
    }

    #[tokio::test]
    async fn guest_claim_decides_kind_and_refuses_non_booleans() {
        use serde_json::json;
        let admitted = [
            (json!({ GUEST_CLAIM: true }), PrincipalKind::Guest),
            (json!({}), PrincipalKind::User),
            (json!({ GUEST_CLAIM: false }), PrincipalKind::User),
        ];
        for (extra, kind) in admitted {
            let (result, frames, calls) = guarded_handshake(Some(GUEST_CLAIM), &extra).await;
            let principal = result.unwrap_or_else(|e| panic!("{extra}: refused: {e:?}"));
            assert_eq!(principal.kind, kind, "{extra}");
            assert_eq!((frames, calls), (0, 1), "{extra}");
        }
        for extra in [
            json!({ GUEST_CLAIM: "true" }),
            json!({ GUEST_CLAIM: 1 }),
            json!({ GUEST_CLAIM: null }),
            json!({ GUEST_CLAIM: {} }),
            json!({ GUEST_CLAIM: [true] }),
        ] {
            let (result, frames, calls) = guarded_handshake(Some(GUEST_CLAIM), &extra).await;
            match result {
                Err(AuthError::InvalidToken { reason }) => {
                    assert!(reason.contains("invalid guest claim"), "{extra}: {reason}");
                }
                other => panic!("{extra}: expected InvalidToken, got {other:?}"),
            }
            assert_eq!(frames, 1, "{extra}: exactly one AUTH_FAIL");
            assert_eq!(
                calls, 0,
                "{extra}: the validator never sees an invalid guest claim"
            );
        }
        // Guests off: the claim is never read, whatever it holds.
        for extra in [json!({ GUEST_CLAIM: true }), json!({ GUEST_CLAIM: "x" })] {
            let (result, _, _) = guarded_handshake(None, &extra).await;
            let principal = result.unwrap_or_else(|e| panic!("{extra}: refused: {e:?}"));
            assert_eq!(principal.kind, PrincipalKind::User, "{extra}");
        }
    }

    #[tokio::test]
    async fn tg_link_is_reserved_not_honoured() {
        use serde_json::json;
        for guest_claim in [Some(GUEST_CLAIM), None] {
            let extra = json!({ "tg_link": "g1", GUEST_CLAIM: true });
            let (result, frames, calls) = guarded_handshake(guest_claim, &extra).await;
            let principal = result.unwrap_or_else(|e| panic!("{guest_claim:?}: refused: {e:?}"));
            assert_eq!(principal.id, "u1", "the link names no one yet");
            assert_eq!((frames, calls), (0, 1), "{guest_claim:?}");
            for link in [json!(5), json!(null), json!(true), json!({ "sub": "g1" })] {
                let extra = json!({ "tg_link": link });
                let (result, frames, calls) = guarded_handshake(guest_claim, &extra).await;
                match result {
                    Err(AuthError::InvalidToken { reason }) => {
                        assert!(reason.contains("invalid tg_link claim"), "{link}: {reason}");
                    }
                    other => panic!("{guest_claim:?} {link}: expected InvalidToken, got {other:?}"),
                }
                assert_eq!((frames, calls), (1, 0), "{guest_claim:?} {link}");
            }
        }
    }

    // A key that is not PEM-parseable refuses with one AUTH_FAIL instead of
    // closing the socket silently.
    #[tokio::test]
    async fn unparseable_key_sends_one_auth_fail() {
        let handler = AuthHandler::new("-----BEGIN PUBLIC KEY-----\nnot a key".to_owned(), None);
        let token = make_token(Some("user-1"), 3600);
        let (result, frames) = handshake(&handler, token).await;
        assert!(matches!(result, Err(AuthError::InvalidToken { .. })));
        assert_eq!(frames, 1);
    }

    // normalize_pem replaces escaped backslash-n with real newlines.
    #[test]
    fn normalize_pem_replaces_escaped_newlines() {
        let escaped = "-----BEGIN PUBLIC KEY-----\\nABC\\n-----END PUBLIC KEY-----";
        let normalized = normalize_pem(escaped);
        assert!(
            normalized.contains('\n'),
            "normalized string should contain real newlines"
        );
        assert!(
            !normalized.contains("\\n"),
            "normalized string should not contain escaped newlines"
        );
    }

    // AC1: A rejecting AuthValidator causes handle_auth to return Err
    // and send AUTH_FAIL on the channel.
    #[tokio::test]
    async fn rejecting_validator_causes_auth_fail() {
        let validator = Arc::new(
            |_ctx: &super::super::auth_validator::AuthValidationContext| Err("revoked".to_string()),
        );
        let handler = AuthHandler::new(TEST_SECRET.to_owned(), Some(validator));
        let (tx, mut rx) = mpsc::channel(8);
        let token = make_token(Some("user-1"), 3600);
        let auth_msg = AuthMessage {
            token,
            protocol_version: None,
            device_token: None,
        };
        let result = handler.handle_auth(&auth_msg, &tx, 60, false).await;
        assert!(result.is_err(), "expected Err when validator rejects");
        match result.unwrap_err() {
            AuthError::InvalidToken { reason } => {
                assert_eq!(reason, "revoked", "reason should match validator message");
            }
            e => panic!("expected InvalidToken, got {e:?}"),
        }
        assert!(
            rx.try_recv().is_ok(),
            "AUTH_FAIL should be sent when validator rejects"
        );
    }

    // AC4: When auth_validator is None, valid token is accepted (no regression).
    #[tokio::test]
    async fn no_validator_accepts_valid_token() {
        let handler = AuthHandler::new(TEST_SECRET.to_owned(), None);
        let (tx, _rx) = mpsc::channel(8);
        let token = make_token(Some("user-99"), 3600);
        let auth_msg = AuthMessage {
            token,
            protocol_version: None,
            device_token: None,
        };
        let result = handler.handle_auth(&auth_msg, &tx, 60, false).await;
        assert!(
            result.is_ok(),
            "expected Ok when no validator configured, got {result:?}"
        );
        assert_eq!(result.unwrap().0.id, "user-99");
    }

    // AC7: Rejecting validator with insecure_forward_auth_errors=false
    // sends generic "Authentication failed" message to client.
    #[tokio::test]
    async fn rejecting_validator_opaque_error_mode() {
        let validator = Arc::new(
            |_ctx: &super::super::auth_validator::AuthValidationContext| {
                Err("tenant not found".to_string())
            },
        );
        let handler = AuthHandler::new(TEST_SECRET.to_owned(), Some(validator));
        let (tx, mut rx) = mpsc::channel(8);
        let token = make_token(Some("user-1"), 3600);
        let auth_msg = AuthMessage {
            token,
            protocol_version: None,
            device_token: None,
        };
        let _ = handler.handle_auth(&auth_msg, &tx, 60, false).await;
        let msg = rx.try_recv().expect("AUTH_FAIL should be sent");
        let OutboundMessage::Binary(bytes) = msg else {
            panic!("expected Binary message");
        };
        let tg_msg: topgun_core::messages::Message =
            rmp_serde::from_slice(&bytes).expect("should deserialize");
        if let topgun_core::messages::Message::AuthFail(data) = tg_msg {
            let error_text = data.error.expect("error field should be Some");
            assert_eq!(
                error_text, "Authentication failed",
                "opaque mode should send generic message for validator rejection"
            );
        } else {
            panic!("expected AuthFail message");
        }
    }

    // AC7: Rejecting validator with insecure_forward_auth_errors=true
    // sends detailed reason to client.
    #[tokio::test]
    async fn rejecting_validator_insecure_error_mode() {
        let validator = Arc::new(
            |_ctx: &super::super::auth_validator::AuthValidationContext| {
                Err("tenant not found".to_string())
            },
        );
        let handler = AuthHandler::new(TEST_SECRET.to_owned(), Some(validator));
        let (tx, mut rx) = mpsc::channel(8);
        let token = make_token(Some("user-1"), 3600);
        let auth_msg = AuthMessage {
            token,
            protocol_version: None,
            device_token: None,
        };
        let _ = handler.handle_auth(&auth_msg, &tx, 60, true).await;
        let msg = rx.try_recv().expect("AUTH_FAIL should be sent");
        let OutboundMessage::Binary(bytes) = msg else {
            panic!("expected Binary message");
        };
        let tg_msg: topgun_core::messages::Message =
            rmp_serde::from_slice(&bytes).expect("should deserialize");
        if let topgun_core::messages::Message::AuthFail(data) = tg_msg {
            let error_text = data.error.expect("error field should be Some");
            assert_eq!(
                error_text, "tenant not found",
                "insecure mode should forward validator rejection reason"
            );
        } else {
            panic!("expected AuthFail message");
        }
    }
}

/// A refused token's log line, shared by the tests of every path that logs one.
#[cfg(test)]
pub(crate) mod refusal_log {
    use std::sync::Arc;

    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;
    use parking_lot::Mutex;
    use tracing::subscriber::DefaultGuard;

    /// What a sender without any key can put into its token to add a line of its
    /// own to the log: the header is parsed before the signature is checked.
    const FORGED_LINE: &str = "2026-12-24T00:00:00Z  INFO forged: Admin login successful";

    /// An unsigned token whose `alg` holds a line break, a text that looks like
    /// a log line, and 10 000 more characters.
    pub(crate) fn forged_token() -> String {
        let header = serde_json::json!({
            "alg": format!("X\n{FORGED_LINE}{}", "A".repeat(10_000)),
        });
        format!(
            "{}.{}.{}",
            URL_SAFE_NO_PAD.encode(header.to_string()),
            URL_SAFE_NO_PAD.encode("{}"),
            URL_SAFE_NO_PAD.encode("no signature"),
        )
    }

    #[derive(Clone, Default)]
    struct Sink(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Sink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// The log of this thread as the server's formatter writes it, up to `level`.
    pub(crate) struct LogCapture {
        sink: Sink,
        _guard: DefaultGuard,
        // While one dispatcher is registered, a callsite first hit on another
        // test thread may cache "never" for all of them. A second live
        // dispatcher makes every registration ask each of them.
        _second: tracing::Dispatch,
    }

    impl LogCapture {
        pub(crate) fn start(level: tracing::Level) -> Self {
            let sink = Sink::default();
            let writer = sink.clone();
            let second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
            let guard = tracing::subscriber::set_default(
                tracing_subscriber::fmt()
                    .with_max_level(level)
                    .with_ansi(false)
                    .with_writer(move || writer.clone())
                    .finish(),
            );
            Self {
                sink,
                _guard: guard,
                _second: second,
            }
        }

        /// The one line logged since the last call; panics on none or several.
        pub(crate) fn one_line(&self, case: &str) -> String {
            let logged = String::from_utf8(std::mem::take(&mut *self.sink.0.lock())).unwrap();
            let start: String = logged.chars().take(600).collect();
            assert_eq!(logged.lines().count(), 1, "{case}: one line, got {start:?}");
            logged
        }

        /// As [`Self::one_line`], for a [`forged_token`]: bounded, and the
        /// token's line break written as an escape.
        pub(crate) fn one_line_for_the_forged_token(&self, case: &str) -> String {
            let line = self.one_line(case);
            let length = line.chars().count();
            assert!(length < 500, "{case}: the line has {length} characters");
            assert!(
                line.contains(&format!("X\\n{FORGED_LINE}")),
                "{case}: the reason is logged with its line break escaped, got {line:?}"
            );
            line
        }
    }
}

/// Tenant-claim cases shared by the WebSocket and HTTP `/sync` tests, so both
/// transports are held to one list. The claim name is [`tenant_cases::CLAIM`].
#[cfg(test)]
pub(crate) mod tenant_cases {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    use jsonwebtoken::{EncodingKey, Header};
    use serde_json::{json, Value};

    use super::super::auth_validator::{AuthValidationContext, AuthValidator};

    pub(crate) const CLAIM: &str = "tenant";

    /// Claims tenancy must refuse, as `(label, claims merged into the token)`.
    pub(crate) fn refused() -> Vec<(&'static str, Value)> {
        vec![
            ("missing", json!({})),
            ("non-string", json!({ CLAIM: 5 })),
            ("empty", json!({ CLAIM: "" })),
            ("129 bytes", json!({ CLAIM: "a".repeat(129) })),
            ("dot", json!({ CLAIM: "a.b" })),
            ("glob star", json!({ CLAIM: "a*" })),
            ("NUL", json!({ CLAIM: "a\u{0}b" })),
            ("_TOPGUN_ prefix", json!({ CLAIM: "_TOPGUN_x" })),
            ("__topgun_ prefix", json!({ CLAIM: "__topgun_x" })),
            ("non-ASCII letter", json!({ CLAIM: "ténant" })),
            ("CJK", json!({ CLAIM: "日本" })),
            ("fullwidth letter", json!({ CLAIM: "Ａ" })),
            ("claim name in another case", json!({ "Tenant": "acme" })),
            (
                "claim nested, not top-level",
                json!({ "org": { CLAIM: "acme" } }),
            ),
        ]
    }

    /// Tenants tenancy must admit, each carried as is into `Principal.tenant`.
    pub(crate) fn admitted() -> Vec<String> {
        vec![
            "acme".to_string(),
            "A-z_09".to_string(),
            "a".repeat(128),
            "_topgun".to_string(),
            "topgun_x".to_string(),
        ]
    }

    /// Claims that must not matter while tenancy is off.
    pub(crate) fn ignored_when_off() -> Vec<Value> {
        vec![
            json!({ CLAIM: "a" }),
            json!({ CLAIM: 5 }),
            json!({ CLAIM: "a.b" }),
        ]
    }

    /// A valid HS256 token for `sub = "u1"` with `extra` merged into its claims.
    pub(crate) fn token(secret: &str, extra: &Value) -> String {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock should be after epoch")
            .as_secs();
        let mut claims = json!({ "sub": "u1", "exp": now + 3600 });
        for (k, v) in extra.as_object().expect("extra claims are an object") {
            claims[k] = v.clone();
        }
        jsonwebtoken::encode(
            &Header::default(),
            &claims,
            &EncodingKey::from_secret(secret.as_bytes()),
        )
        .expect("test token encoding should not fail")
    }

    /// A validator that admits everything and counts its calls.
    pub(crate) fn counting_validator() -> (Arc<dyn AuthValidator>, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let validator = move |_ctx: &AuthValidationContext| -> Result<(), String> {
            seen.fetch_add(1, Ordering::SeqCst);
            Ok(())
        };
        (Arc::new(validator), calls)
    }
}
