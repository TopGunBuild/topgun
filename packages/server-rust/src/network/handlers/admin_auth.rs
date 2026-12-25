//! Admin authentication middleware for axum handlers.
//!
//! Provides `AdminClaims`, an axum extractor that validates a JWT Bearer token
//! and verifies the caller has the `"admin"` role. Handlers that require admin
//! access simply add `AdminClaims` to their parameter list.

use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use jsonwebtoken::errors::ErrorKind;
use jsonwebtoken::{Algorithm, Validation};

use super::admin_types::ErrorResponse;
use super::auth::{apply_iss_aud_validation, decode_error_reason, decode_jwt_key};
use super::auth_validator::AuthValidationContext;
use super::AppState;

/// The `iss` of the tokens the built-in login issues. Only the admin API knows
/// it: a client connection goes by the configured issuer and audience alone.
pub(super) const LOGIN_ISSUER: &str = "topgun-admin-login";

/// Error type returned when admin authentication fails.
#[derive(Debug)]
pub enum AdminAuthError {
    /// No Authorization header or invalid Bearer format.
    MissingToken,
    /// JWT is invalid, expired, or malformed.
    InvalidToken(String),
    /// JWT is valid but lacks the `"admin"` role.
    Forbidden,
    /// Tenancy is on and the JWT carries the tenant claim (named here): the
    /// admin plane works across tenants, so a tenant's token never enters it.
    TenantToken(String),
    /// Guest principals are on and the JWT is a guest token (its guest claim,
    /// named here, is `true`): a guest never enters the admin plane, whatever
    /// its roles.
    GuestToken(String),
    /// JWT secret not configured on the server.
    NotConfigured,
}

impl IntoResponse for AdminAuthError {
    fn into_response(self) -> Response {
        let (status, error_msg) = match self {
            Self::MissingToken => (
                StatusCode::UNAUTHORIZED,
                "missing or invalid Bearer token".to_string(),
            ),
            Self::InvalidToken(ref _e) => (
                StatusCode::UNAUTHORIZED,
                "invalid or expired token".to_string(),
            ),
            Self::Forbidden => (StatusCode::FORBIDDEN, "admin role required".to_string()),
            Self::TenantToken(claim) => (
                StatusCode::FORBIDDEN,
                format!("the admin API refuses a token carrying the tenant claim `{claim}`"),
            ),
            Self::GuestToken(claim) => (
                StatusCode::FORBIDDEN,
                format!("the admin API refuses a guest token (claim `{claim}`)"),
            ),
            Self::NotConfigured => (
                StatusCode::UNAUTHORIZED,
                "authentication not configured".to_string(),
            ),
        };

        let body = Json(ErrorResponse {
            code: status.as_u16().into(),
            message: error_msg,
            field: None,
        });

        (status, body).into_response()
    }
}

/// Refuses a token as invalid. The answer does not say why, so the log has to.
fn refuse_token(reason: String) -> AdminAuthError {
    tracing::warn!(reason = %reason, "admin token refused");
    AdminAuthError::InvalidToken(reason)
}

/// Axum extractor that validates a JWT Bearer token and requires the `"admin"` role.
///
/// Usage in a handler:
/// ```ignore
/// async fn admin_endpoint(claims: AdminClaims) -> impl IntoResponse {
///     // claims.user_id and claims.roles are available
/// }
/// ```
#[derive(Debug, Clone)]
pub struct AdminClaims {
    /// The authenticated user's identifier (from JWT `sub` claim).
    pub user_id: String,
    /// Roles from the JWT.
    pub roles: Vec<String>,
}

impl FromRequestParts<AppState> for AdminClaims {
    type Rejection = AdminAuthError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        // Second enforcement layer for the no-auth admin bypass: even if a route
        // is mistakenly mounted, refuse to synthesize the superuser when the admin
        // plane is disabled (no-auth posture on a non-loopback bind). This is
        // evaluated BEFORE the no-JWT-secret bypass so a disabled plane never falls
        // through to the synthesized identity.
        if !state.admin_enabled {
            return Err(AdminAuthError::NotConfigured);
        }

        // The synthesized local-admin identity fires ONLY when the admin plane is
        // enabled (admin_enabled == true) AND no JWT secret is configured
        // (TOPGUN_NO_AUTH=1). In that posture the bind is loopback-only, so the
        // admin control plane is reachable only from localhost — synthesizing a
        // local-admin identity here is safe and lets the zero-config dashboard
        // panels return real data without requiring a token-minting path.
        let Some(jwt_secret) = state.jwt_secret.as_deref() else {
            return Ok(AdminClaims {
                user_id: "local-admin".to_string(),
                roles: vec!["admin".to_string()],
            });
        };

        // Extract Bearer token from Authorization header
        let auth_header = parts
            .headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .ok_or(AdminAuthError::MissingToken)?;

        let token = auth_header
            .strip_prefix("Bearer ")
            .ok_or(AdminAuthError::MissingToken)?;

        if token.is_empty() {
            return Err(AdminAuthError::MissingToken);
        }

        // Validate JWT — do NOT clear required_spec_claims so that `exp` is
        // enforced. Use the configured clock skew tolerance for leeway.
        let (algorithm, key) = decode_jwt_key(jwt_secret).map_err(refuse_token)?;
        // Decode into serde_json::Value to obtain raw_claims for AuthValidationContext.
        let decode = |issuer: Option<&str>, audience: Option<&str>| {
            let mut validation = Validation::new(algorithm);
            apply_iss_aud_validation(&mut validation, issuer, audience);
            validation.leeway = state.config.jwt_clock_skew_secs;
            jsonwebtoken::decode::<serde_json::Value>(token, &key, &validation)
        };
        let issuer = state.config.jwt_issuer.as_deref();
        let audience = state.config.jwt_audience.as_deref();
        let mut decoded = decode(issuer, audience);
        // A token of the built-in login carries neither configured claim, only its
        // own issuer. The login signs with a shared secret, so under a public key
        // that issuer can only be somebody else's.
        if decoded.is_err()
            && (issuer.is_some() || audience.is_some())
            && algorithm == Algorithm::HS256
        {
            let login = decode(Some(LOGIN_ISSUER), None);
            // Not a login token: the first refusal is the one that explains it.
            let other_issuer = login.as_ref().is_err_and(|e| match e.kind() {
                ErrorKind::InvalidIssuer => true,
                ErrorKind::MissingRequiredClaim(claim) => claim == "iss",
                _ => false,
            });
            if !other_issuer {
                decoded = login;
            }
        }
        let raw_claims = decoded
            .map_err(|e| refuse_token(decode_error_reason(&e)))?
            .claims;

        // Reject tokens without a subject claim — anonymous identity is not
        // permitted for admin endpoints.
        let user_id = raw_claims["sub"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| refuse_token("missing sub claim in JWT".to_string()))?;

        // A tenant token is refused whatever the claim's value (an explicit
        // `null` included) and whatever its roles, so the answer names the
        // claim rather than a missing role. Keys match exactly, as in JWT.
        if let Some(claim) = state.config.tenant_claim.as_deref() {
            if raw_claims
                .as_object()
                .is_some_and(|claims| claims.contains_key(claim))
            {
                return Err(AdminAuthError::TenantToken(claim.to_owned()));
            }
        }

        // Decided as the client path decides the kind, before the role check so
        // a guest token carrying `admin` is refused by name.
        if let Some(claim) = state.config.guest_claim.as_deref() {
            match raw_claims.get(claim) {
                None | Some(serde_json::Value::Bool(false)) => {}
                Some(serde_json::Value::Bool(true)) => {
                    return Err(AdminAuthError::GuestToken(claim.to_owned()));
                }
                Some(_) => {
                    return Err(refuse_token(format!(
                        "invalid guest claim `{claim}` in JWT"
                    )));
                }
            }
        }

        let roles: Vec<String> = raw_claims["roles"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();

        // Verify admin role before calling custom validator.
        if !roles.iter().any(|r| r == "admin") {
            return Err(AdminAuthError::Forbidden);
        }

        // Call custom validator after signature verification if configured.
        // Admin endpoints are internal-facing — always forward the full reason string.
        if let Some(ref validator) = state.auth_validator {
            let ctx = AuthValidationContext {
                user_id: user_id.clone(),
                roles: roles.clone(),
                raw_claims,
            };
            if let Err(reason) = validator.validate(&ctx).await {
                tracing::warn!(user_id = %user_id, reason = %reason, "custom auth validator rejected admin token");
                return Err(AdminAuthError::InvalidToken(reason));
            }
        }

        Ok(AdminClaims { user_id, roles })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::FromRequestParts;
    use axum::http::{header, Request};
    use jsonwebtoken::{EncodingKey, Header};
    use serde::Serialize;
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    use crate::network::config::NetworkConfig;
    use crate::network::handlers::AppState;

    const TEST_SECRET: &str = "test-admin-secret";

    /// Minimal claims struct for building test admin tokens.
    #[derive(Serialize)]
    struct TestAdminClaims {
        sub: Option<String>,
        roles: Vec<String>,
        exp: u64,
    }

    /// Encode a token with given claims, using `exp_offset_secs` relative to now.
    fn make_token(sub: Option<&str>, exp_offset_secs: i64) -> String {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock should be after epoch")
            .as_secs();
        #[allow(clippy::cast_sign_loss)]
        let exp = if exp_offset_secs >= 0 {
            now + exp_offset_secs as u64
        } else {
            now.saturating_sub((-exp_offset_secs) as u64)
        };
        let claims = TestAdminClaims {
            sub: sub.map(str::to_owned),
            roles: vec!["admin".to_string()],
            exp,
        };
        jsonwebtoken::encode(
            &Header::default(),
            &claims,
            &EncodingKey::from_secret(TEST_SECRET.as_bytes()),
        )
        .expect("test token encoding should not fail")
    }

    /// Construct a minimal `AppState` for testing.
    fn test_state(leeway: u64) -> AppState {
        let config = NetworkConfig {
            jwt_clock_skew_secs: leeway,
            ..NetworkConfig::default()
        };
        AppState {
            config: Arc::new(config),
            jwt_secret: Some(TEST_SECRET.to_owned()),
            ..AppState::for_test()
        }
    }

    /// Build request parts with a Bearer token in the Authorization header.
    fn parts_with_bearer(token: &str) -> Parts {
        let req = Request::builder()
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(())
            .expect("request construction should not fail");
        let (parts, ()) = req.into_parts();
        parts
    }

    // AC8 + AC9: valid signature but no sub claim is rejected with HTTP 401
    #[tokio::test]
    async fn missing_sub_rejected() {
        let state = test_state(60);
        let token = make_token(None, 3600);
        let mut parts = parts_with_bearer(&token);
        let result = AdminClaims::from_request_parts(&mut parts, &state).await;
        assert!(result.is_err(), "expected Err when sub is missing");
        match result.unwrap_err() {
            AdminAuthError::InvalidToken(msg) => {
                assert!(
                    msg.contains("sub"),
                    "error should mention 'sub', got: {msg}"
                );
            }
            e => panic!("expected InvalidToken, got {e:?}"),
        }
    }

    // AC1 equivalent: expired token (1 hour ago) is rejected
    #[tokio::test]
    async fn expired_token_rejected() {
        let state = test_state(60);
        let token = make_token(Some("admin-user"), -3600);
        let mut parts = parts_with_bearer(&token);
        let result = AdminClaims::from_request_parts(&mut parts, &state).await;
        assert!(result.is_err(), "expected Err for expired token");
        assert!(
            matches!(result.unwrap_err(), AdminAuthError::InvalidToken(_)),
            "should be InvalidToken"
        );
    }

    // AC3 equivalent: token expired 30s ago is accepted when leeway is 60s
    #[tokio::test]
    async fn token_within_leeway_accepted() {
        let state = test_state(60);
        let token = make_token(Some("admin-user"), -30);
        let mut parts = parts_with_bearer(&token);
        let result = AdminClaims::from_request_parts(&mut parts, &state).await;
        assert!(
            result.is_ok(),
            "token 30s expired should be accepted within 60s leeway, got {result:?}"
        );
    }

    // AC4 equivalent: token expired 90s ago is rejected when leeway is 60s
    #[tokio::test]
    async fn token_beyond_leeway_rejected() {
        let state = test_state(60);
        let token = make_token(Some("admin-user"), -90);
        let mut parts = parts_with_bearer(&token);
        let result = AdminClaims::from_request_parts(&mut parts, &state).await;
        assert!(
            result.is_err(),
            "token 90s expired should be rejected with 60s leeway"
        );
    }

    // Valid admin token is accepted
    #[tokio::test]
    async fn valid_admin_token_accepted() {
        let state = test_state(60);
        let token = make_token(Some("admin-user"), 3600);
        let mut parts = parts_with_bearer(&token);
        let result = AdminClaims::from_request_parts(&mut parts, &state).await;
        assert!(
            result.is_ok(),
            "valid admin token should be accepted, got {result:?}"
        );
        let claims = result.unwrap();
        assert_eq!(claims.user_id, "admin-user");
        assert!(claims.roles.contains(&"admin".to_string()));
    }

    // NOT a real key — RSA 2048-bit test pair generated for unit tests only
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

    /// Encode an RS256 admin token with the given sub and roles.
    fn make_rs256_admin_token(sub: &str) -> String {
        use jsonwebtoken::Algorithm;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock should be after epoch")
            .as_secs();
        let exp = now + 3600;
        let claims = TestAdminClaims {
            sub: Some(sub.to_owned()),
            roles: vec!["admin".to_string()],
            exp,
        };
        let encoding_key = EncodingKey::from_rsa_pem(TEST_RSA_PRIVATE_PEM.as_bytes())
            .expect("test RSA private key should be valid PEM");
        jsonwebtoken::encode(&Header::new(Algorithm::RS256), &claims, &encoding_key)
            .expect("RS256 admin token encoding should not fail")
    }

    /// Build an `AppState` with the RSA public key as `jwt_secret`.
    fn test_state_rsa(leeway: u64) -> AppState {
        let config = NetworkConfig {
            jwt_clock_skew_secs: leeway,
            ..NetworkConfig::default()
        };
        AppState {
            config: Arc::new(config),
            jwt_secret: Some(TEST_RSA_PUBLIC_PEM.to_owned()),
            ..AppState::for_test()
        }
    }

    // RS256 admin token accepted when jwt_secret is the RSA public key PEM.
    #[tokio::test]
    async fn rs256_admin_token_accepted() {
        let state = test_state_rsa(60);
        let token = make_rs256_admin_token("admin-rsa-user");
        let mut parts = parts_with_bearer(&token);
        let result = AdminClaims::from_request_parts(&mut parts, &state).await;
        assert!(
            result.is_ok(),
            "RS256 admin token with matching RSA public key should be accepted, got {result:?}"
        );
        let claims = result.unwrap();
        assert_eq!(claims.user_id, "admin-rsa-user");
        assert!(claims.roles.contains(&"admin".to_string()));
    }

    // -----------------------------------------------------------------------
    // AuthValidator integration tests
    // -----------------------------------------------------------------------

    /// Build a minimal `AppState` for testing with an optional validator.
    fn test_state_with_validator(
        validator: Option<Arc<dyn crate::network::handlers::auth_validator::AuthValidator>>,
    ) -> AppState {
        let config = NetworkConfig {
            jwt_clock_skew_secs: 60,
            ..NetworkConfig::default()
        };
        AppState {
            config: Arc::new(config),
            jwt_secret: Some(TEST_SECRET.to_owned()),
            auth_validator: validator,
            ..AppState::for_test()
        }
    }

    /// AC3: A rejecting `AuthValidator` causes `AdminClaims` extractor to return `Err(InvalidToken)`.
    #[tokio::test]
    async fn rejecting_validator_returns_invalid_token() {
        let validator = Arc::new(
            |_ctx: &crate::network::handlers::auth_validator::AuthValidationContext| {
                Err("ip not allowlisted".to_string())
            },
        );
        let state = test_state_with_validator(Some(validator));
        let token = make_token(Some("admin-user"), 3600);
        let mut parts = parts_with_bearer(&token);
        let result = AdminClaims::from_request_parts(&mut parts, &state).await;
        assert!(result.is_err(), "expected Err when validator rejects");
        match result.unwrap_err() {
            AdminAuthError::InvalidToken(reason) => {
                assert_eq!(
                    reason, "ip not allowlisted",
                    "admin path should forward full reason"
                );
            }
            e => panic!("expected InvalidToken, got {e:?}"),
        }
    }

    /// AC4: When `auth_validator` is `None`, valid admin token is accepted (no regression).
    #[tokio::test]
    async fn no_validator_accepts_valid_admin_token() {
        let state = test_state_with_validator(None);
        let token = make_token(Some("admin-user"), 3600);
        let mut parts = parts_with_bearer(&token);
        let result = AdminClaims::from_request_parts(&mut parts, &state).await;
        assert!(
            result.is_ok(),
            "no validator should accept valid admin token, got {result:?}"
        );
        assert_eq!(result.unwrap().user_id, "admin-user");
    }

    // -----------------------------------------------------------------------
    // AC1: No-auth bypass (jwt_secret: None)
    // -----------------------------------------------------------------------

    /// AC1: With no JWT secret configured (no-auth posture), the extractor
    /// synthesizes a local-admin identity without requiring any token.
    #[tokio::test]
    async fn no_auth_state_synthesizes_local_admin() {
        let state = AppState {
            jwt_secret: None,
            ..AppState::for_test()
        };
        // No Authorization header — should still succeed because jwt_secret is None.
        let req = axum::http::Request::builder()
            .body(())
            .expect("request construction should not fail");
        let (mut parts, ()) = req.into_parts();
        let result = AdminClaims::from_request_parts(&mut parts, &state).await;
        assert!(
            result.is_ok(),
            "no-auth state should synthesize local-admin, got {result:?}"
        );
        let claims = result.unwrap();
        assert_eq!(
            claims.user_id, "local-admin",
            "synthesized user_id should be 'local-admin'"
        );
        assert!(
            claims.roles.contains(&"admin".to_string()),
            "synthesized roles should contain 'admin'"
        );
    }

    /// Layer-2 backstop: when the admin plane is disabled (`admin_enabled ==
    /// false`) the extractor MUST refuse to synthesize the local-admin superuser
    /// EVEN with no JWT secret configured — so a future route-mounting regression
    /// cannot re-open the no-auth admin bypass on a non-loopback bind.
    #[tokio::test]
    async fn no_auth_disabled_plane_rejected() {
        let state = AppState {
            admin_enabled: false,
            jwt_secret: None,
            ..AppState::for_test()
        };
        // No Authorization header and no JWT secret — without the guard this would
        // synthesize the superuser; with the guard it must be rejected.
        let req = axum::http::Request::builder()
            .body(())
            .expect("request construction should not fail");
        let (mut parts, ()) = req.into_parts();
        let result = AdminClaims::from_request_parts(&mut parts, &state).await;
        assert!(
            result.is_err(),
            "disabled admin plane must reject even with jwt_secret=None, got {result:?}"
        );
    }

    // -----------------------------------------------------------------------
    // AC2: Auth-enabled no-regression tests
    // -----------------------------------------------------------------------

    /// With `jwt_secret` configured but no Authorization header, the extractor
    /// returns `MissingToken` (401 — no regression from the bypass change).
    #[tokio::test]
    async fn auth_enabled_no_header_returns_missing_token() {
        let state = test_state(60);
        let req = axum::http::Request::builder()
            .body(())
            .expect("request construction should not fail");
        let (mut parts, ()) = req.into_parts();
        let result = AdminClaims::from_request_parts(&mut parts, &state).await;
        assert!(result.is_err(), "expected Err when no Authorization header");
        assert!(
            matches!(result.unwrap_err(), AdminAuthError::MissingToken),
            "should be MissingToken"
        );
    }

    /// With `jwt_secret` configured and an invalid/expired token, the extractor
    /// returns `InvalidToken` (no regression from the bypass change).
    #[tokio::test]
    async fn auth_enabled_invalid_token_returns_invalid_token() {
        let state = test_state(0);
        let mut parts = parts_with_bearer("not.a.valid.jwt");
        let result = AdminClaims::from_request_parts(&mut parts, &state).await;
        assert!(result.is_err(), "expected Err for invalid token");
        assert!(
            matches!(result.unwrap_err(), AdminAuthError::InvalidToken(_)),
            "should be InvalidToken"
        );
    }

    // -----------------------------------------------------------------------
    // AC8: the admin plane refuses a token carrying the tenant claim
    // -----------------------------------------------------------------------

    /// `GET /api/admin/maps` with a token of `claims` (plus `sub` and `exp`),
    /// tenancy on with claim `org_id` when `tenancy_on`.
    async fn get_maps(
        tenancy_on: bool,
        validator: Option<Arc<dyn crate::network::handlers::auth_validator::AuthValidator>>,
        claims: serde_json::Value,
    ) -> (StatusCode, String) {
        get_maps_with(
            NetworkConfig {
                tenant_claim: tenancy_on.then(|| "org_id".to_string()),
                ..NetworkConfig::default()
            },
            validator,
            claims,
        )
        .await
    }

    /// `GET /api/admin/maps` with a token of `claims` (plus `sub` and `exp`)
    /// against a server configured by `config`.
    async fn get_maps_with(
        config: NetworkConfig,
        validator: Option<Arc<dyn crate::network::handlers::auth_validator::AuthValidator>>,
        claims: serde_json::Value,
    ) -> (StatusCode, String) {
        let mut token = serde_json::json!({
            "sub": "operator",
            "exp": jsonwebtoken::get_current_timestamp() + 3600,
        });
        token
            .as_object_mut()
            .unwrap()
            .extend(claims.as_object().unwrap().clone());
        let token = jsonwebtoken::encode(
            &Header::default(),
            &token,
            &EncodingKey::from_secret(TEST_SECRET.as_bytes()),
        )
        .unwrap();
        let state = AppState {
            config: Arc::new(config),
            jwt_secret: Some(TEST_SECRET.to_owned()),
            auth_validator: validator,
            ..AppState::for_test()
        };
        get_maps_as(state, &token).await
    }

    /// `GET /api/admin/maps` with `token`, as it stands.
    async fn get_maps_as(state: AppState, token: &str) -> (StatusCode, String) {
        use axum::routing::get;
        use tower::ServiceExt;

        let resp = axum::Router::new()
            .route(
                "/api/admin/maps",
                get(crate::network::handlers::admin::list_maps),
            )
            .with_state(state)
            .oneshot(
                Request::builder()
                    .uri("/api/admin/maps")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let message = serde_json::from_slice::<serde_json::Value>(&body).unwrap()["message"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        (status, message)
    }

    fn assert_refused_as_tenant_token((status, message): (StatusCode, String), case: &str) {
        assert_eq!(status, StatusCode::FORBIDDEN, "{case}: {message}");
        assert!(
            message.contains("`org_id`") && !message.contains("admin role required"),
            "{case}: the answer must name the tenant claim, got {message:?}"
        );
    }

    #[tokio::test]
    async fn tenancy_on_refuses_a_token_carrying_the_tenant_claim() {
        use serde_json::json;
        for value in [json!("acme"), json!(5), json!(null)] {
            let (status, message) =
                get_maps(true, None, json!({ "roles": ["admin"], "org_id": value })).await;
            assert_refused_as_tenant_token((status, message), &format!("admin, org_id={value}"));
        }
        // Whatever its roles: not "admin role required".
        assert_refused_as_tenant_token(
            get_maps(true, None, json!({ "roles": ["viewer"], "org_id": "acme" })).await,
            "no admin role",
        );
        // Before the custom validator.
        let rejecting = Arc::new(
            |_ctx: &crate::network::handlers::auth_validator::AuthValidationContext| {
                Err("validator ran".to_string())
            },
        );
        assert_refused_as_tenant_token(
            get_maps(
                true,
                Some(rejecting),
                json!({ "roles": ["admin"], "org_id": "acme" }),
            )
            .await,
            "with a rejecting validator",
        );
    }

    /// An admin token without the configured key passes the extractor; the
    /// handler then answers 503, as `AppState::for_test()` has no store.
    #[tokio::test]
    async fn tenancy_on_admits_an_admin_token_without_the_tenant_claim() {
        use serde_json::json;
        for claims in [
            json!({ "roles": ["admin"], "tenant": "acme" }),
            json!({ "roles": ["admin"], "Org_id": "acme" }),
        ] {
            let (status, message) = get_maps(true, None, claims.clone()).await;
            assert_eq!(
                status,
                StatusCode::SERVICE_UNAVAILABLE,
                "{claims}: {message}"
            );
        }
    }

    /// [G] Tenancy off: the claim is never looked at.
    #[tokio::test]
    async fn tenancy_off_admits_an_admin_token_carrying_the_claim() {
        let (status, message) = get_maps(
            false,
            None,
            serde_json::json!({ "roles": ["admin"], "org_id": "acme" }),
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{message}");
    }

    /// A guest token never enters the admin plane, even with the `admin` role;
    /// a non-boolean guest claim is an invalid token; a user token, and any
    /// token with guest principals off, pass the extractor (503: no store).
    #[tokio::test]
    async fn the_admin_api_refuses_guest_tokens() {
        use serde_json::json;
        let guests_on = || NetworkConfig {
            guest_claim: Some("tg_guest".to_string()),
            ..NetworkConfig::default()
        };
        let (status, message) = get_maps_with(
            guests_on(),
            None,
            json!({ "roles": ["admin"], "tg_guest": true }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{message}");
        assert!(
            message.contains("guest token") && message.contains("`tg_guest`"),
            "the answer names the guest claim, got {message:?}"
        );
        let (status, message) = get_maps_with(
            guests_on(),
            None,
            json!({ "roles": ["admin"], "tg_guest": "true" }),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{message}");
        for (config, claims) in [
            (
                guests_on(),
                json!({ "roles": ["admin"], "tg_guest": false }),
            ),
            (guests_on(), json!({ "roles": ["admin"] })),
            (
                NetworkConfig::default(),
                json!({ "roles": ["admin"], "tg_guest": true }),
            ),
        ] {
            let (status, message) = get_maps_with(config, None, claims.clone()).await;
            assert_eq!(
                status,
                StatusCode::SERVICE_UNAVAILABLE,
                "{claims}: {message}"
            );
        }
    }

    // -----------------------------------------------------------------------
    // Issuer and audience, and the log line of a refused token
    // -----------------------------------------------------------------------

    const ISSUER: &str = "https://idp.example";
    const AUDIENCE: &str = "this-app";

    /// A server that asks for `issuer` and `audience`, with `secret` as its key.
    fn state_asking(secret: &str, issuer: Option<&str>, audience: Option<&str>) -> AppState {
        AppState {
            config: Arc::new(NetworkConfig {
                jwt_issuer: issuer.map(str::to_owned),
                jwt_audience: audience.map(str::to_owned),
                ..NetworkConfig::default()
            }),
            jwt_secret: Some(secret.to_owned()),
            ..AppState::for_test()
        }
    }

    /// An admin token with the given `iss` and `aud`, signed for the server's
    /// kind of key: RS256 with the test key pair, or HS256 with the test secret.
    fn admin_token(rsa: bool, iss: Option<&str>, aud: Option<&str>, expires_in: i64) -> String {
        let now = i64::try_from(jsonwebtoken::get_current_timestamp()).unwrap();
        let mut claims = serde_json::json!({
            "sub": "operator",
            "roles": ["admin"],
            "exp": now + expires_in,
        });
        for (name, value) in [("iss", iss), ("aud", aud)] {
            if let Some(value) = value {
                claims[name] = value.into();
            }
        }
        let (header, key) = if rsa {
            (
                Header::new(jsonwebtoken::Algorithm::RS256),
                EncodingKey::from_rsa_pem(TEST_RSA_PRIVATE_PEM.as_bytes()).unwrap(),
            )
        } else {
            (
                Header::default(),
                EncodingKey::from_secret(TEST_SECRET.as_bytes()),
            )
        };
        jsonwebtoken::encode(&header, &claims, &key).unwrap()
    }

    #[tokio::test]
    async fn the_admin_api_checks_issuer_and_audience() {
        const OTHER: Option<&str> = Some("other");
        const LOGIN: Option<&str> = Some("topgun-admin-login");
        let (iss, aud) = (Some(ISSUER), Some(AUDIENCE));
        // (RSA key, configured issuer and audience, the token's, admitted)
        let cases = [
            (false, (iss, aud), (iss, aud), true),
            (false, (iss, aud), (iss, OTHER), false),
            (false, (iss, aud), (OTHER, aud), false),
            (false, (iss, aud), (iss, None), false),
            (false, (iss, aud), (None, aud), false),
            (false, (iss, aud), (None, None), false),
            (false, (None, aud), (None, aud), true),
            (false, (None, aud), (OTHER, aud), true),
            (false, (None, aud), (OTHER, OTHER), false),
            (false, (None, aud), (None, None), false),
            (false, (iss, None), (iss, None), true),
            (false, (iss, None), (iss, OTHER), true),
            (false, (iss, None), (OTHER, OTHER), false),
            (false, (iss, None), (None, None), false),
            (true, (iss, aud), (iss, aud), true),
            (true, (iss, aud), (iss, OTHER), false),
            // No login token can exist under a public key.
            (true, (iss, aud), (LOGIN, aud), false),
            (true, (None, aud), (LOGIN, None), false),
            (true, (iss, None), (LOGIN, None), false),
            (false, (None, None), (None, None), true),
            (false, (None, None), (OTHER, OTHER), true),
            (true, (None, None), (OTHER, OTHER), true),
        ];
        for (rsa, configured, claims, admitted) in cases {
            let secret = if rsa {
                TEST_RSA_PUBLIC_PEM
            } else {
                TEST_SECRET
            };
            let state = state_asking(secret, configured.0, configured.1);
            let token = admin_token(rsa, claims.0, claims.1, 3600);
            let (status, message) = get_maps_as(state, &token).await;
            // Past the extractor the handler answers 503: no store.
            let expected = if admitted {
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::UNAUTHORIZED
            };
            assert_eq!(
                status, expected,
                "rsa={rsa}, configured {configured:?}, token {claims:?}: {message}"
            );
        }
    }

    #[tokio::test]
    async fn a_refused_token_logs_its_reason_once_and_never_itself() {
        use crate::network::handlers::auth::refusal_log::{forged_token, LogCapture};

        let log = LogCapture::start(tracing::Level::WARN);
        let asking = || state_asking(TEST_SECRET, None, Some(AUDIENCE));
        for (case, token, named, not_named) in [
            (
                "wrong audience",
                admin_token(false, Some(ISSUER), Some("other"), 3600),
                "InvalidAudience",
                "claim: iss",
            ),
            (
                "an expired login",
                admin_token(false, Some("topgun-admin-login"), None, -3600),
                "ExpiredSignature",
                "claim: aud",
            ),
            (
                "neither claim",
                admin_token(false, None, None, 3600),
                "claim: aud",
                "claim: iss",
            ),
        ] {
            let answer = get_maps_as(asking(), &token).await;
            assert_eq!(
                answer,
                (
                    StatusCode::UNAUTHORIZED,
                    "invalid or expired token".to_string()
                ),
                "{case}"
            );
            let line = log.one_line(case);
            assert!(line.contains("WARN"), "{case}: {line:?}");
            assert!(
                line.contains(named) && !line.contains(not_named),
                "{case}: {line:?}"
            );
            assert!(!line.contains(&token), "{case}: the token is logged");
        }

        let rejecting = AppState {
            auth_validator: Some(Arc::new(|_ctx: &AuthValidationContext| {
                Err("revoked".to_string())
            })),
            ..asking()
        };
        let token = admin_token(false, None, Some(AUDIENCE), 3600);
        let answer = get_maps_as(rejecting, &token).await;
        assert_eq!(answer.1, "invalid or expired token");
        let line = log.one_line("custom validator");
        assert!(
            line.contains("custom auth validator rejected admin token"),
            "{line:?}"
        );

        let answer = get_maps_as(asking(), &forged_token()).await;
        assert_eq!(answer.1, "invalid or expired token");
        let line = log.one_line_for_the_forged_token("admin API");
        assert!(line.contains("WARN"), "{line:?}");
    }
}
