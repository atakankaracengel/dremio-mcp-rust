// Ported from dremio/dremio-mcp (https://github.com/dremio/dremio-mcp),
// Copyright 2025 Dremio Corporation, licensed under the Apache License, Version 2.0.
// Modified and re-implemented in Rust; see LICENSE and NOTICE.

use crate::api::transport::{send, ApiError, RequestSpec};
use crate::settings::{self, HttpRetry, OAuth2 as OAuth2Config, Settings};
use anyhow::Result;
use axum::extract::Query;
use axum::response::Html;
use base64::Engine;
use rand::RngCore;
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use tokio::sync::oneshot;

fn base64_url_no_pad(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// Python `get_pkce_pair(length=96)`.
pub fn get_pkce_pair(length: usize) -> (String, String) {
    let len = length.clamp(43, 128);
    let mut bytes = vec![0u8; len];
    rand::rng().fill_bytes(&mut bytes);
    let code_verifier = base64_url_no_pad(&bytes);
    let mut hasher = Sha256::new();
    hasher.update(code_verifier.as_bytes());
    let code_challenge = base64_url_no_pad(&hasher.finalize());
    (code_verifier, code_challenge)
}

#[derive(Debug, Deserialize)]
pub struct TokenResponse {
    pub access_token: Option<String>,
    pub refresh_token: Option<String>,
    pub expires_in: Option<i64>,
    pub dremio_user_identifier: Option<String>,
}

fn issuer_for(settings: &Settings) -> Result<(String, String), ApiError> {
    let dremio = settings
        .dremio
        .as_ref()
        .ok_or_else(|| ApiError::Config("Dremio is not configured".into()))?;
    let (_, token, _) = dremio
        .auth_endpoints()
        .ok_or_else(|| ApiError::Config("OAuth is not supported for this Dremio instance".into()))?;
    let authorize = dremio
        .auth_endpoints()
        .map(|(a, _, _)| a)
        .unwrap_or_default();
    Ok((authorize, token))
}

fn persist_tokens(
    settings: &Settings,
    client_id: &str,
    tokens: &TokenResponse,
) -> Result<(), ApiError> {
    let access = tokens
        .access_token
        .clone()
        .ok_or_else(|| ApiError::Deserialization("Token response is missing access_token".into()))?;
    let expires_in = tokens.expires_in.unwrap_or(3600);
    let expiry = chrono::Utc::now() + chrono::Duration::seconds(expires_in - 10);
    {
        let lock = settings::global_settings();
        let mut guard = lock.write().unwrap_or_else(|e| e.into_inner());
        if let Some(dremio) = guard.dremio.as_mut() {
            dremio.pat = Some(access);
            let old_refresh = dremio.oauth2.as_ref().and_then(|o| o.refresh_token.clone());
            dremio.oauth2 = Some(OAuth2Config {
                client_id: client_id.to_string(),
                refresh_token: tokens.refresh_token.clone().or(old_refresh),
                dremio_user_identifier: tokens.dremio_user_identifier.clone(),
                expiry: Some(expiry.to_rfc3339()),
            });
        }
        if let Some(path) = settings::configured_config_path() {
            let _ = settings::write_settings(Some(&path), &guard, false);
        }
    }
    let _ = settings;
    Ok(())
}

async fn post_token_form(token_url: &str, form: &[(String, String)]) -> Result<TokenResponse, ApiError> {
    // Use the shared transport but as application/x-www-form-urlencoded.
    let client = crate::api::transport::http_client();
    let response = client
        .post(token_url)
        .form(form)
        .send()
        .await
        .map_err(|e| ApiError::Transport(format!("{e}")))?;
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(ApiError::Http {
            status: status.as_u16(),
            reason: status
                .canonical_reason()
                .unwrap_or("")
                .to_string(),
            url: token_url.to_string(),
            body: text,
        });
    }
    serde_json::from_str(&text)
        .map_err(|e| ApiError::Deserialization(format!("Unable to parse token response: {e}")))
}

/// Refresh the OAuth access token using the stored refresh token, if possible.
pub async fn try_refresh(settings: &Settings) -> Result<TokenResponse, ApiError> {
    let dremio = settings
        .dremio
        .as_ref()
        .ok_or_else(|| ApiError::Config("Dremio is not configured".into()))?;
    let oauth = dremio
        .oauth2
        .as_ref()
        .ok_or_else(|| ApiError::Config("OAuth is not configured".into()))?;
    let refresh_token = oauth
        .refresh_token
        .clone()
        .ok_or_else(|| ApiError::Config("No refresh token available".into()))?;
    let (_, token_url) = issuer_for(settings)?;
    let form = vec![
        ("grant_type".to_string(), "refresh_token".to_string()),
        ("refresh_token".to_string(), refresh_token),
        ("client_id".to_string(), oauth.client_id.clone()),
    ];
    let tokens = post_token_form(&token_url, &form).await?;
    persist_tokens(settings, &oauth.client_id, &tokens)?;
    Ok(tokens)
}

async fn interactive_login(settings: &Settings) -> Result<TokenResponse, ApiError> {
    let dremio = settings
        .dremio
        .as_ref()
        .ok_or_else(|| ApiError::Config("Dremio is not configured".into()))?;
    let oauth = dremio.oauth2.as_ref().ok_or_else(|| {
        ApiError::Config("oauth_client_id is not set in the config file".into())
    })?;
    let client_id = oauth.client_id.clone();
    let (authorize_url, token_url) = issuer_for(settings)?;
    let redirect_port: u16 = 8976;
    let redirect_uri = format!("http://localhost:{redirect_port}");
    let (code_verifier, code_challenge) = get_pkce_pair(96);
    let scope = "dremio.all offline_access";
    let mut auth_url = url::Url::parse(&authorize_url)
        .map_err(|e| ApiError::Config(format!("Invalid authorize URL: {e}")))?;
    auth_url
        .query_pairs_mut()
        .append_pair("client_id", &client_id)
        .append_pair("response_type", "code")
        .append_pair("redirect_uri", &redirect_uri)
        .append_pair("scope", scope)
        .append_pair("code_challenge", &code_challenge)
        .append_pair("code_challenge_method", "S256");
    tracing::info!("Opening browser to {auth_url}");
    let _ = webbrowser::open(auth_url.as_str());

    let (tx, rx) = oneshot::channel::<String>();
    let tx = std::sync::Arc::new(tokio::sync::Mutex::new(Some(tx)));
    let app = axum::Router::new().route(
        "/",
        axum::routing::get(move |Query(params): Query<HashMap<String, String>>| {
            let tx = tx.clone();
            async move {
                if let Some(code) = params.get("code").cloned() {
                    if let Some(sender) = tx.lock().await.take() {
                        let _ = sender.send(code);
                    }
                    Html("<html><body><h1>Authentication complete</h1><p>You can close this window.</p></body></html>")
                } else {
                    Html("<html><body><h1>Authentication failed</h1></body></html>")
                }
            }
        }),
    );
    let addr = format!("localhost:{redirect_port}");
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .map_err(|e| ApiError::Transport(format!("Unable to bind {addr}: {e}")))?;
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let code = rx
        .await
        .map_err(|_| ApiError::Transport("OAuth redirect was cancelled".into()))?;
    server.abort();

    let form = vec![
        ("client_id".to_string(), client_id.clone()),
        ("code_verifier".to_string(), code_verifier),
        ("code".to_string(), code),
        ("grant_type".to_string(), "authorization_code".to_string()),
        ("redirect_uri".to_string(), redirect_uri),
    ];
    let tokens = post_token_form(&token_url, &form).await?;
    persist_tokens(settings, &client_id, &tokens)?;
    Ok(tokens)
}

/// Make sure `settings`'s Dremio PAT is a valid, non-expired access token,
/// refreshing or performing the browser PKCE flow when needed.
/// Updates the global settings and config file with the new tokens.
pub async fn ensure_access_token(settings: &Settings) -> Result<String, ApiError> {
    if let Ok(tokens) = try_refresh(settings).await {
        if let Some(token) = tokens.access_token {
            return Ok(token);
        }
    }
    let tokens = interactive_login(settings).await?;
    tokens
        .access_token
        .ok_or_else(|| ApiError::Deserialization("Token response is missing access_token".into()))
}

/// Unused helper kept for parity with `exchange_pat_for_jwt` tests.
#[allow(dead_code)]
async fn _unused(_: &HttpRetry) {
    let _ = send(RequestSpec::get(String::new(), "", &HttpRetry::default())).await;
    let _ = Value::Null;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_pair_matches_rfc_length_and_challenge() {
        let (verifier, challenge) = get_pkce_pair(96);
        assert_eq!(verifier.len(), 128);
        assert_eq!(challenge.len(), 43);
        let mut hasher = Sha256::new();
        hasher.update(verifier.as_bytes());
        assert_eq!(base64_url_no_pad(&hasher.finalize()), challenge);
    }
}
