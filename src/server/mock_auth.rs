// Ported from dremio/dremio-mcp (https://github.com/dremio/dremio-mcp),
// Copyright 2025 Dremio Corporation, licensed under the Apache License, Version 2.0.
// Modified and re-implemented in Rust; see LICENSE and NOTICE.

use crate::server::auth::AccessToken;
use axum::extract::{Query, State};
use axum::response::{IntoResponse, Response};
use axum::Json;
use base64::Engine;
use jsonwebtoken::{decode, encode, Algorithm, DecodingKey, EncodingKey, Header, Validation};
use rand::RngCore;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    rand::rng().fill_bytes(&mut buf);
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

#[derive(Clone)]
struct PendingCode {
    client_id: String,
    #[allow(dead_code)]
    redirect_uri: String,
    code_challenge: String,
    code_challenge_method: String,
    sub: String,
    aud: String,
}

#[derive(Clone)]
struct RefreshTokenEntry {
    sub: String,
    aud: String,
    client_id: String,
    issued_at: u64,
}

/// Self-contained HS256 JWT issuer for `--mock` mode.
pub struct MockJwtIssuer {
    secret: String,
    issuer_url: String,
    default_expiry: u64,
    refresh_token_expiry: u64,
    pending_codes: Mutex<HashMap<String, PendingCode>>,
    refresh_tokens: Mutex<HashMap<String, RefreshTokenEntry>>,
}

impl MockJwtIssuer {
    pub fn new(issuer_url: impl Into<String>, default_expiry: u64, refresh_token_expiry: u64) -> Self {
        let issuer_url = issuer_url.into();
        let issuer_url = issuer_url.trim_end_matches('/').to_string();
        tracing::info!(
            "MockJWTIssuer initialised: issuer={issuer_url}, token_expiry={default_expiry}s, refresh_token_expiry={refresh_token_expiry}s"
        );
        Self {
            secret: random_hex(32),
            issuer_url,
            default_expiry,
            refresh_token_expiry,
            pending_codes: Mutex::new(HashMap::new()),
            refresh_tokens: Mutex::new(HashMap::new()),
        }
    }

    pub fn issuer_url(&self) -> &str {
        &self.issuer_url
    }

    pub fn issue_token(&self, sub: &str, aud: &str, scopes: Option<Vec<&str>>) -> String {
        let now = now_secs();
        let payload = json!({
            "iss": self.issuer_url,
            "sub": sub,
            "aud": aud,
            "exp": now + self.default_expiry,
            "iat": now,
            "scopes": scopes.unwrap_or_else(|| vec!["read"]),
        });
        let key = EncodingKey::from_secret(self.secret.as_bytes())
            .expect("mock JWT secret cannot be empty");
        let token = encode(&Header::new(Algorithm::HS256), &payload, &key)
            .expect("mock JWT encoding cannot fail");
        tracing::info!("Issued mock JWT: sub={sub}, aud={aud}, expires_in={}s", self.default_expiry);
        token
    }

    pub fn verify_token(&self, token: &str) -> Option<Value> {
        let mut validation = Validation::new(Algorithm::HS256);
        validation.validate_aud = false;
        validation.validate_exp = true;
        validation.leeway = 0;
        let key = DecodingKey::from_secret(self.secret.as_bytes()).ok()?;
        match decode::<Value>(token, &key, &validation) {
            Ok(data) => {
                tracing::info!("Mock JWT verified: sub={:?}", data.claims.get("sub"));
                Some(data.claims)
            }
            Err(_) => {
                tracing::info!("Mock JWT verification failed");
                None
            }
        }
    }

    pub fn issue_authorization_code(
        &self,
        client_id: &str,
        redirect_uri: &str,
        code_challenge: &str,
        code_challenge_method: &str,
    ) -> String {
        let code = uuid::Uuid::new_v4().to_string();
        self.pending_codes.lock().unwrap().insert(
            code.clone(),
            PendingCode {
                client_id: client_id.to_string(),
                redirect_uri: redirect_uri.to_string(),
                code_challenge: code_challenge.to_string(),
                code_challenge_method: code_challenge_method.to_string(),
                sub: "mock-user".to_string(),
                aud: "mock-audience".to_string(),
            },
        );
        tracing::info!("Issued authorization code for client_id={client_id}, redirect_uri={redirect_uri}");
        code
    }

    pub fn exchange_code(&self, code: &str, code_verifier: &str) -> Option<Value> {
        let params = self.pending_codes.lock().unwrap().remove(code)?;
        if params.code_challenge_method == "S256" {
            let digest = Sha256::digest(code_verifier.as_bytes());
            let expected = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest);
            if expected != params.code_challenge {
                tracing::info!(
                    "Code exchange failed: PKCE verification failed for client_id={}",
                    params.client_id
                );
                return None;
            }
        }
        tracing::info!("Exchanging authorization code for client_id={}", params.client_id);
        let access_token = self.issue_token(&params.sub, &params.aud, None);
        let refresh_token = random_hex(32);
        self.refresh_tokens.lock().unwrap().insert(
            refresh_token.clone(),
            RefreshTokenEntry {
                sub: params.sub,
                aud: params.aud,
                client_id: params.client_id,
                issued_at: now_secs(),
            },
        );
        Some(json!({
            "access_token": access_token,
            "refresh_token": refresh_token,
            "expires_in": self.default_expiry,
            "token_type": "Bearer",
        }))
    }

    pub fn refresh(&self, refresh_token: &str) -> Option<Value> {
        let mut guard = self.refresh_tokens.lock().unwrap();
        let params = guard.get(refresh_token)?.clone();
        if now_secs().saturating_sub(params.issued_at) > self.refresh_token_expiry {
            tracing::info!("Refresh token expired for client_id={}", params.client_id);
            guard.remove(refresh_token);
            return None;
        }
        tracing::info!("Refreshing token for client_id={}", params.client_id);
        let access_token = self.issue_token(&params.sub, &params.aud, None);
        let new_refresh = random_hex(32);
        guard.insert(
            new_refresh.clone(),
            RefreshTokenEntry {
                issued_at: now_secs(),
                ..params
            },
        );
        guard.remove(refresh_token);
        Some(json!({
            "access_token": access_token,
            "refresh_token": new_refresh,
            "expires_in": self.default_expiry,
            "token_type": "Bearer",
        }))
    }
}

/// Token verifier delegating to a `MockJwtIssuer`.
pub struct MockTokenVerifier {
    issuer: Arc<MockJwtIssuer>,
}

impl MockTokenVerifier {
    pub fn new(issuer: Arc<MockJwtIssuer>) -> Self {
        tracing::info!("MockTokenVerifier initialised");
        Self { issuer }
    }

    pub async fn verify_token(&self, token: &str) -> Option<AccessToken> {
        if token.is_empty() {
            tracing::info!("MockTokenVerifier: empty token");
            return None;
        }
        let claims = self.issuer.verify_token(token)?;
        tracing::info!("MockTokenVerifier: token accepted for sub={:?}", claims.get("sub"));
        Some(AccessToken {
            token: token.to_string(),
            client_id: "mock-client".to_string(),
            scopes: vec!["read".to_string(), "jwt_verified".to_string()],
            expires_at: claims.get("exp").and_then(|v| v.as_i64()),
        })
    }
}

// ---------------------------------------------------------------------------
// Mock OAuth routes
// ---------------------------------------------------------------------------

pub async fn mock_register(body: Option<Json<Value>>) -> Json<Value> {
    let body = body.map(|Json(v)| v).unwrap_or(Value::Null);
    let client_id = format!("mock-{}", uuid::Uuid::new_v4());
    let client_name = body
        .get("client_name")
        .and_then(|v| v.as_str())
        .unwrap_or("mock-client")
        .to_string();
    tracing::info!("mock_register: client_name={client_name}, client_id={client_id}");
    Json(json!({
        "client_id": client_id,
        "client_name": client_name,
        "redirect_uris": body.get("redirect_uris").cloned().unwrap_or(json!([])),
        "grant_types": body.get("grant_types").cloned().unwrap_or(json!(["authorization_code"])),
        "response_types": body.get("response_types").cloned().unwrap_or(json!(["code"])),
        "token_endpoint_auth_method": "none",
    }))
}

pub async fn mock_authorize(
    State(issuer): State<Arc<MockJwtIssuer>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let client_id = params.get("client_id").cloned().unwrap_or_else(|| "unknown".into());
    let redirect_uri = params.get("redirect_uri").cloned().unwrap_or_default();
    let state = params.get("state").cloned().unwrap_or_default();
    let code_challenge = params.get("code_challenge").cloned().unwrap_or_default();
    let code_challenge_method = params
        .get("code_challenge_method")
        .cloned()
        .unwrap_or_else(|| "S256".into());
    tracing::info!("mock_authorize: client_id={client_id}, redirect_uri={redirect_uri}");
    let code = issuer.issue_authorization_code(
        &client_id,
        &redirect_uri,
        &code_challenge,
        &code_challenge_method,
    );
    let sep = if redirect_uri.contains('?') { '&' } else { '?' };
    let location = format!(
        "{redirect_uri}{sep}code={}&state={}",
        urlencoding_encode(&code),
        urlencoding_encode(&state)
    );
    tracing::info!("mock_authorize: redirecting to {redirect_uri}");
    // Python Starlette `RedirectResponse(url, status_code=302)`.
    (
        axum::http::StatusCode::FOUND,
        [(axum::http::header::LOCATION, location)],
    )
        .into_response()
}

fn urlencoding_encode(s: &str) -> String {
    percent_encoding::utf8_percent_encode(s, percent_encoding::NON_ALPHANUMERIC).to_string()
}

pub async fn mock_token(
    State(issuer): State<Arc<MockJwtIssuer>>,
    body: Result<axum::extract::Form<HashMap<String, String>>, axum::extract::rejection::FormRejection>,
) -> Response {
    let body = match body {
        Ok(axum::extract::Form(map)) => map,
        Err(_) => HashMap::new(),
    };
    let grant_type = body.get("grant_type").cloned().unwrap_or_default();
    tracing::info!("mock_token: grant_type={grant_type}");
    if grant_type == "authorization_code" {
        let code = body.get("code").cloned().unwrap_or_default();
        let verifier = body.get("code_verifier").cloned().unwrap_or_default();
        return match issuer.exchange_code(&code, &verifier) {
            Some(v) => {
                tracing::info!("mock_token: authorization_code exchange succeeded");
                Json(v).into_response()
            }
            None => {
                tracing::info!("mock_token: authorization_code exchange failed");
                (axum::http::StatusCode::BAD_REQUEST, Json(json!({"error": "invalid_grant"}))).into_response()
            }
        };
    }
    if grant_type == "refresh_token" {
        let rt = body.get("refresh_token").cloned().unwrap_or_default();
        return match issuer.refresh(&rt) {
            Some(v) => {
                tracing::info!("mock_token: refresh_token exchange succeeded");
                Json(v).into_response()
            }
            None => {
                tracing::info!("mock_token: refresh_token exchange failed");
                (axum::http::StatusCode::BAD_REQUEST, Json(json!({"error": "invalid_grant"}))).into_response()
            }
        };
    }
    tracing::info!("mock_token: unsupported grant_type={grant_type}");
    (
        axum::http::StatusCode::BAD_REQUEST,
        Json(json!({"error": "unsupported_grant_type"})),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn mock_issuer_roundtrip() {
        let issuer = Arc::new(MockJwtIssuer::new("http://localhost:8000", 3600, 86400));
        let token = issuer.issue_token("mock-user", "mock-audience", None);
        assert!(issuer.verify_token(&token).is_some());
        let verifier = MockTokenVerifier::new(issuer.clone());
        let access = verifier.verify_token(&token).await.unwrap();
        assert_eq!(access.client_id, "mock-client");

        let (verifier_code, challenge) = crate::api::oauth2::get_pkce_pair(96);
        let code = issuer.issue_authorization_code("c1", "http://localhost/cb", &challenge, "S256");
        let tokens = issuer.exchange_code(&code, &verifier_code).unwrap();
        assert!(tokens["access_token"].is_string());
        // code is single-use
        assert!(issuer.exchange_code(&code, &verifier_code).is_none());
        let refresh = tokens["refresh_token"].as_str().unwrap();
        let refreshed = issuer.refresh(refresh).unwrap();
        assert!(refreshed["access_token"].is_string());
        assert!(issuer.refresh(refresh).is_none());
    }
}
