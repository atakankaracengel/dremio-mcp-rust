// Ported from dremio/dremio-mcp (https://github.com/dremio/dremio-mcp),
// Copyright 2025 Dremio Corporation, licensed under the Apache License, Version 2.0.
// Modified and re-implemented in Rust; see LICENSE and NOTICE.

use crate::api::transport::http_client;
use crate::settings::Settings;
use base64::Engine;
use jsonwebtoken::jwk::{Jwk, JwkSet};
use jsonwebtoken::{decode, decode_header, Algorithm, DecodingKey, Validation};
#[allow(unused_imports)]
use jsonwebtoken as _jsonwebtoken;
use serde_json::Value;
use std::sync::RwLock;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct AccessToken {
    pub token: String,
    pub client_id: String,
    pub scopes: Vec<String>,
    pub expires_at: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct VerifiedClaims {
    pub exp: Option<i64>,
    pub org_id: Option<String>,
    pub user_id: Option<String>,
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum TokenError {
    #[error("token expired")]
    Expired,
}

/// JWKS-based JWT verifier with cached keyset and one refresh-on-failure retry.
pub struct JwksVerifier {
    jwks_uri: String,
    lifespan: Duration,
    cache: RwLock<Option<(Instant, Vec<Jwk>)>>,
}

impl JwksVerifier {
    pub fn new(jwks_uri: String, lifespan_secs: i64) -> Self {
        tracing::info!("JWKS verifier initialised with uri={jwks_uri}, cache={lifespan_secs}s");
        Self {
            jwks_uri,
            lifespan: Duration::from_secs(lifespan_secs.max(0) as u64),
            cache: RwLock::new(None),
        }
    }

    async fn load_keys(&self, force: bool) -> Option<Vec<Jwk>> {
        if !force {
            if let Ok(guard) = self.cache.read() {
                if let Some((fetched_at, keys)) = guard.as_ref() {
                    if fetched_at.elapsed() < self.lifespan {
                        return Some(keys.clone());
                    }
                }
            }
        }
        let response = http_client()
            .get(&self.jwks_uri)
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .map_err(|e| tracing::warn!("JWKS fetch failed: {e}"))
            .ok()?;
        if !response.status().is_success() {
            tracing::warn!("JWKS fetch returned status {}", response.status());
            return None;
        }
        let set: JwkSet = response.json().await.ok()?;
        let keys = set.keys;
        if let Ok(mut guard) = self.cache.write() {
            *guard = Some((Instant::now(), keys.clone()));
        }
        Some(keys)
    }

    fn verify_with_keys(token: &str, keys: &[Jwk]) -> Result<Option<VerifiedClaims>, TokenError> {
        let header = match decode_header(token) {
            Ok(h) => h,
            Err(_) => return Ok(None),
        };
        let alg = match header.alg {
            Algorithm::RS256 | Algorithm::ES256 | Algorithm::ES384 => header.alg,
            _ => return Ok(None),
        };
        let candidates: Vec<&Jwk> = match header.kid.as_deref() {
            Some(kid) => keys
                .iter()
                .filter(|k| k.common.key_id.as_deref() == Some(kid))
                .collect(),
            None => keys.iter().collect(),
        };
        let mut validation = Validation::new(alg);
        validation.validate_aud = false;
        validation.leeway = 0;
        validation.required_spec_claims.remove("exp");
        for jwk in candidates {
            let Ok(key) = DecodingKey::from_jwk(jwk) else {
                continue;
            };
            match decode::<Value>(token, &key, &validation) {
                Ok(data) => {
                    let claims = data.claims;
                    let flatten = |key: &str| -> Option<Value> {
                        match claims.get(key) {
                            Some(Value::Array(list)) => list.first().cloned(),
                            Some(Value::Null) | None => None,
                            Some(other) => Some(other.clone()),
                        }
                    };
                    let exp = flatten("exp")
                        .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)));
                    let org_id = flatten("aud").and_then(|v| v.as_str().map(|s| s.to_string()));
                    let user_id = flatten("sub").and_then(|v| v.as_str().map(|s| s.to_string()));
                    return Ok(Some(VerifiedClaims {
                        exp,
                        org_id,
                        user_id,
                    }));
                }
                Err(e) => match e.kind() {
                    jsonwebtoken::errors::ErrorKind::ExpiredSignature => {
                        return Err(TokenError::Expired)
                    }
                    _ => continue,
                },
            }
        }
        Ok(None)
    }

    /// Mirrors Python `JWKSVerifier.verify`: returns `Ok(None)` when
    /// verification cannot be performed (or fails), `Err(TokenError::Expired)`
    /// when the token is expired, and `Ok(Some(claims))` on success.
    pub async fn verify(&self, token: &str) -> Result<Option<VerifiedClaims>, TokenError> {
        let keys = self.load_keys(false).await.unwrap_or_default();
        match Self::verify_with_keys(token, &keys) {
            Ok(Some(claims)) => Ok(Some(claims)),
            Err(e) => Err(e),
            Ok(None) => {
                tracing::info!("JWKS cache miss or fetch error, refreshing and retrying");
                let Some(fresh) = self.load_keys(true).await else {
                    return Ok(None);
                };
                match Self::verify_with_keys(token, &fresh) {
                    Ok(Some(claims)) => Ok(Some(claims)),
                    Err(e) => Err(e),
                    Ok(None) => {
                        tracing::warn!(
                            "JWKS verification failed after cache refresh, jwks_uri={}",
                            self.jwks_uri
                        );
                        Ok(None)
                    }
                }
            }
        }
    }
}

/// Dremio PATs encode a 16-byte UUID and 30 random bytes as standard Base64
/// (64 chars, 46 decoded bytes, canonical re-encoding).
pub fn is_dremio_pat(token: &str) -> bool {
    if token.len() != 64 {
        return false;
    }
    let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(token) else {
        return false;
    };
    decoded.len() == 46 && base64::engine::general_purpose::STANDARD.encode(&decoded) == token
}

/// Exchange a Dremio PAT for a JWT via RFC 8693 token exchange. Requires an
/// HTTPS token endpoint.
pub async fn exchange_pat_for_jwt(pat: &str, token_endpoint: &str) -> Option<String> {
    if url::Url::parse(token_endpoint).ok()?.scheme() != "https" {
        tracing::warn!("PAT exchange requires an HTTPS token endpoint");
        return None;
    }
    let form = [
        ("subject_token", pat.to_string()),
        (
            "subject_token_type",
            "urn:ietf:params:oauth:token-type:dremio:personal-access-token".to_string(),
        ),
        (
            "grant_type",
            "urn:ietf:params:oauth:grant-type:token-exchange".to_string(),
        ),
        ("scope", "dremio.all".to_string()),
    ];
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .ok()?;
    let response = client.post(token_endpoint).form(&form).send().await.ok()?;
    if response.status() != reqwest::StatusCode::OK {
        return None;
    }
    let payload: Value = response.json().await.ok()?;
    payload
        .get("access_token")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
}

/// Extract `aud` from a JWT without signature verification (used only when
/// `jwks_uri` is not configured but `extract_org_id_from_jwt` is enabled).
pub fn extract_jwt_aud(token: &str) -> Option<String> {
    let payload = token.split('.').nth(1)?;
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .ok()?;
    let claims: Value = serde_json::from_slice(&decoded).ok()?;
    match claims.get("aud")? {
        Value::Array(list) => list.first().and_then(|v| v.as_str().map(|s| s.to_string())),
        Value::String(s) => Some(s.clone()),
        _ => None,
    }
}

/// Mirrors `DelegatingTokenVerifier` from mcp.py.
pub struct TokenVerifier {
    jwks_verifier: Option<JwksVerifier>,
}

impl TokenVerifier {
    pub fn from_settings(settings: &Settings) -> Option<Self> {
        let dremio = settings.dremio.as_ref()?;
        let jwks_uri = dremio.jwks_uri.clone().filter(|s| !s.is_empty());
        Some(Self {
            jwks_verifier: jwks_uri.map(|uri| JwksVerifier::new(uri, dremio.jwks_cache_lifespan())),
        })
    }

    pub async fn verify_token(&self, token: &str) -> Option<AccessToken> {
        self.verify_token_inner(token, true, None).await
    }

    fn verify_token_inner<'a>(
        &'a self,
        token: &'a str,
        allow_pat_exchange: bool,
        settings: Option<&'a Settings>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<AccessToken>> + Send + 'a>> {
        Box::pin(async move {
            if token.is_empty() {
                tracing::info!("Token not provided");
                return None;
            }
            let owned;
            let settings = match settings {
                Some(s) => s,
                None => {
                    owned = crate::settings::instance();
                    &owned
                }
            };
            let Some(dremio) = settings.dremio.as_ref() else {
                return None;
            };
            if allow_pat_exchange
                && self.jwks_verifier.is_some()
                && is_dremio_pat(token)
                && dremio.implicit_pat_exchange()
            {
                let Some((_, token_endpoint, _)) = dremio.auth_endpoints() else {
                    return None;
                };
                let Some(exchanged) = exchange_pat_for_jwt(token, &token_endpoint).await else {
                    return None;
                };
                return self.verify_token_inner(&exchanged, false, Some(settings)).await;
            }

            let mut expires_at: Option<i64> = None;
            let mut org_id: Option<String> = None;
            let mut user_id: Option<String> = None;
            if let Some(verifier) = self.jwks_verifier.as_ref() {
                match verifier.verify(token).await {
                    Err(TokenError::Expired) => {
                        tracing::warn!("Token rejected - JWT has expired");
                        return None;
                    }
                    Ok(Some(verified)) => {
                        let buffer = dremio.jwks_token_expiry_buffer_secs();
                        expires_at = verified.exp.map(|exp| exp - buffer);
                        org_id = verified.org_id;
                        user_id = verified.user_id;
                        if let Some(exp) = expires_at {
                            if exp < chrono::Utc::now().timestamp() {
                                tracing::warn!(
                                    "Token rejected - past expiry buffer window, user_id={:?}",
                                    user_id
                                );
                                return None;
                            }
                        }
                    }
                    Ok(None) => {
                        tracing::warn!("JWKS verify() returned None - rejecting token to force reauth");
                        return None;
                    }
                }
            } else if dremio.extract_org_id_from_jwt() {
                org_id = extract_jwt_aud(token);
            }

            if org_id.is_some() && dremio.extract_org_id_from_jwt() {
                crate::api::feature_flags::set_org_id(org_id.clone());
            }

            Some(AccessToken {
                token: token.to_string(),
                client_id: user_id.unwrap_or_else(|| "unknown".to_string()),
                scopes: vec!["read".to_string()],
                expires_at,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_dremio_pat() {
        let raw = [7u8; 46];
        let pat = base64::engine::general_purpose::STANDARD.encode(raw);
        assert_eq!(pat.len(), 64);
        assert!(is_dremio_pat(&pat));
        assert!(!is_dremio_pat("short"));
        assert!(!is_dremio_pat(&"a".repeat(64)));
        let mut non_canonical = pat.clone();
        non_canonical.push('=');
        assert!(!is_dremio_pat(&non_canonical));
    }

    #[test]
    fn extracts_aud_without_verification() {
        let claims = serde_json::json!({"aud": ["org-1", "other"], "sub": "u"});
        let key = jsonwebtoken::EncodingKey::from_secret(b"secret").unwrap();
        let token = jsonwebtoken::encode(
            &jsonwebtoken::Header::new(Algorithm::HS256),
            &claims,
            &key,
        )
        .unwrap();
        assert_eq!(extract_jwt_aud(&token).as_deref(), Some("org-1"));
    }
}
