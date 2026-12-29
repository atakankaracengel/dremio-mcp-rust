// Ported from dremio/dremio-mcp (https://github.com/dremio/dremio-mcp),
// Copyright 2025 Dremio Corporation, licensed under the Apache License, Version 2.0.
// Modified and re-implemented in Rust; see LICENSE and NOTICE.

use crate::server::auth::AccessToken;
use crate::server::mock_auth;
use crate::server::oauth_metadata;
use crate::server::{DremioMcpServer, RequestAuth};
use axum::body::Body;
use axum::extract::{Query, Request, State};
use axum::http::{header, HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Form, Json, Router};
use rmcp::transport::streamable_http_server::session::never::NeverSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;
use tower::ServiceExt;

#[derive(Clone)]
struct HttpState {
    server: DremioMcpServer,
    inner: Router,
}

const MAX_ERROR_BODY_LOG_BYTES: usize = 2048;

pub fn build_app(server: DremioMcpServer, disable_dns_rebinding_protection: bool) -> Router {
    let inner = build_inner(&server, disable_dns_rebinding_protection);
    let state = HttpState { server, inner };
    Router::new().fallback(entry).with_state(state)
}

fn build_inner(server: &DremioMcpServer, disable_dns_rebinding_protection: bool) -> Router {
    let server_for_factory = server.clone();
    // Python's FastMCP runs with `stateless_http=True`: no session IDs, every
    // request is self-contained (mirrored by NeverSessionManager + legacy mode off).
    let mut config = StreamableHttpServerConfig::default().with_legacy_session_mode(false);
    if disable_dns_rebinding_protection {
        config = config.disable_allowed_hosts();
    }
    let service = StreamableHttpService::new(
        move || Ok::<_, std::io::Error>(server_for_factory.clone()),
        Arc::new(NeverSessionManager::default()),
        config,
    );

    let mut router = Router::new()
        .route_service("/mcp", service.clone())
        .route_service("/mcp/", service)
        .route("/healthz", get(healthz))
        .route("/.well-known/oauth-protected-resource", get(protected_resource_metadata_root))
        .route(
            "/.well-known/oauth-protected-resource/{*resource_path}",
            get(protected_resource_metadata_path),
        );

    let state = HttpState {
        server: server.clone(),
        inner: Router::new(),
    };

    if server.mock {
        router = router
            .route("/oauth/register", post(mock_register_handler))
            .route("/oauth/authorize", get(mock_authorize_handler))
            .route("/oauth/token", post(mock_token_handler))
            .route(
                "/.well-known/oauth-authorization-server",
                get(mock_authorization_server_metadata),
            )
            .route(
                "/mcp/{project_id}/.well-known/oauth-authorization-server",
                get(mock_authorization_server_metadata),
            );
    } else {
        router = router
            .route(
                "/.well-known/oauth-authorization-server",
                get(authorization_server_metadata),
            )
            .route(
                "/mcp/{project_id}/.well-known/oauth-authorization-server",
                get(authorization_server_metadata),
            );
    }
    router.with_state(state)
}

async fn healthz() -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        "OK",
    )
        .into_response()
}

fn request_parts_info(uri: &Uri, headers: &HeaderMap) -> (String, Option<String>) {
    let scheme = uri.scheme_str().unwrap_or("http").to_string();
    let host = headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .map(|s| s.to_string());
    (scheme, host)
}

fn protected_metadata_response(server: &DremioMcpServer, uri: &Uri, headers: &HeaderMap, suffix: &str) -> Response {
    let settings = server.settings_snapshot();
    let (scheme, host) = request_parts_info(uri, headers);
    let base = oauth_metadata::request_base_url(&settings, &scheme, host.as_deref());
    let resource_path = oauth_metadata::protected_resource_path(None, suffix);
    if server.mock {
        let issuer_url = server
            .mock_issuer
            .as_ref()
            .map(|i| i.issuer_url().to_string())
            .unwrap_or_else(|| base.clone());
        let normalized = oauth_metadata::normalize_resource_path(resource_path.as_deref());
        return Json(json!({
            "resource": format!("{base}{normalized}"),
            "authorization_servers": [issuer_url],
        }))
        .into_response();
    }
    let metadata = oauth_metadata::build_protected_resource_metadata(
        &settings,
        &base,
        resource_path.as_deref(),
    );
    Json(metadata).into_response()
}

async fn protected_resource_metadata_root(
    State(state): State<HttpState>,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    protected_metadata_response(&state.server, &uri, &headers, "")
}

async fn protected_resource_metadata_path(
    State(state): State<HttpState>,
    axum::extract::Path(resource_path): axum::extract::Path<String>,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    protected_metadata_response(&state.server, &uri, &headers, &resource_path)
}

async fn authorization_server_metadata(State(state): State<HttpState>) -> Response {
    let settings = state.server.settings_snapshot();
    match oauth_metadata::build_authorization_server_metadata(&settings) {
        Some(md) => Json(md).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn mock_authorization_server_metadata(
    State(state): State<HttpState>,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    let settings = state.server.settings_snapshot();
    let (scheme, host) = request_parts_info(&uri, &headers);
    let base = oauth_metadata::request_base_url(&settings, &scheme, host.as_deref());
    let md = json!({
        "issuer": base,
        "authorization_endpoint": format!("{base}/oauth/authorize"),
        "token_endpoint": format!("{base}/oauth/token"),
        "registration_endpoint": format!("{base}/oauth/register"),
        "scopes_supported": ["read", "offline_access"],
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none"],
    });
    Json(md).into_response()
}

async fn mock_register_handler(State(_state): State<HttpState>, body: Option<Json<Value>>) -> Response {
    mock_auth::mock_register(body).await.into_response()
}

async fn mock_authorize_handler(
    State(state): State<HttpState>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let Some(issuer) = state.server.mock_issuer.clone() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    mock_auth::mock_authorize(State(issuer), Query(params)).await
}

async fn mock_token_handler(
    State(state): State<HttpState>,
    body: Result<Form<HashMap<String, String>>, axum::extract::rejection::FormRejection>,
) -> Response {
    let Some(issuer) = state.server.mock_issuer.clone() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    mock_auth::mock_token(State(issuer), body).await
}

/// Extract the `{project_id}` prefix from `/mcp/{project_id}[/...]` following
/// Python's `^/mcp/([\da-z-]+)(/?.*)` pattern.
/// Returns `(project_id, remaining_path)` where remaining_path starts with '/'
/// or is empty.
pub fn parse_project_id_path(path: &str) -> Option<(String, String)> {
    let rest = path.strip_prefix("/mcp/")?;
    let mut end = 0usize;
    for (i, c) in rest.char_indices() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' {
            end = i + c.len_utf8();
        } else {
            break;
        }
    }
    if end == 0 {
        return None;
    }
    let pid = rest[..end].to_string();
    let remaining = &rest[end..];
    Some((pid, remaining.to_string()))
}

async fn verify_request_token(server: &DremioMcpServer, token: &str) -> Option<AccessToken> {
    if server.mock {
        if let Some(v) = server.mock_verifier.as_ref() {
            return v.verify_token(token).await;
        }
        return None;
    }
    match server.token_verifier.as_ref() {
        Some(v) => v.verify_token(token).await,
        None => {
            // No dremio section in settings: cannot verify; reject.
            tracing::warn!("No token verifier configured (missing dremio settings)");
            None
        }
    }
}

fn is_mcp_path(path: &str) -> bool {
    path == "/mcp" || path.starts_with("/mcp/")
}

async fn entry(State(state): State<HttpState>, mut req: Request) -> Response {
    let started = Instant::now();
    let original_uri = req.uri().clone();
    let original_path = original_uri.path().to_string();
    let method = req.method().clone();
    let headers = req.headers().clone();
    let client = req
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|ci| ci.0.ip().to_string());

    // ProjectIdMiddleware: rewrite /mcp/{project_id}[/...] -> /mcp[/...].
    let mut project_id: Option<String> = None;
    let mut remaining = String::new();
    let mut rewritten_path = original_path.clone();
    if is_mcp_path(&original_path) {
        tracing::info!("Request {original_path}");
        if let Some((pid, rem)) = parse_project_id_path(&original_path) {
            let rem_trimmed = rem.trim_end_matches('/').to_string();
            rewritten_path = if rem_trimmed.is_empty() {
                "/mcp".to_string()
            } else {
                format!("/mcp{rem_trimmed}")
            };
            remaining = rem_trimmed;
            project_id = Some(pid.clone());
            crate::api::feature_flags::set_project_id(Some(pid));
        } else {
            tracing::warn!("Path {original_path} doesn't match");
        }
    }

    // Authentication for /mcp paths.
    if is_mcp_path(&original_path) {
        let auth_header = headers
            .get(header::AUTHORIZATION)
            .and_then(|h| h.to_str().ok())
            .map(|s| s.to_string());
        let has_bearer = auth_header
            .as_deref()
            .map(|h| h.starts_with("Bearer "))
            .unwrap_or(false);
        let token = auth_header
            .as_deref()
            .and_then(|h| h.strip_prefix("Bearer "))
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());
        let verified = match token.as_deref() {
            Some(t) => verify_request_token(&state.server, t).await,
            None => None,
        };
        match verified {
            Some(access) => {
                req.extensions_mut().insert(RequestAuth {
                    token: Some(access.token),
                    project_id: project_id.clone(),
                    user_id: Some(access.client_id.clone()),
                    org_id: None,
                });
            }
            None => {
                let settings = state.server.settings_snapshot();
                let (scheme, host) = request_parts_info(&original_uri, &headers);
                let base = oauth_metadata::request_base_url(&settings, &scheme, host.as_deref());
                let resource_path = match &project_id {
                    Some(pid) => format!("/mcp/{pid}{remaining}"),
                    None => original_path.clone(),
                };
                let challenge = oauth_metadata::www_authenticate_challenge(
                    &settings,
                    &base,
                    &resource_path,
                    has_bearer,
                );
                let endpoint = settings.dremio.as_ref().map(|d| d.uri.clone());
                tracing::warn!(
                    path = %original_path,
                    client = client.as_deref().unwrap_or("unknown"),
                    project_id = project_id.as_deref().unwrap_or(""),
                    endpoint = endpoint.as_deref().unwrap_or(""),
                    "Unauthorized request rejected"
                );
                return (
                    StatusCode::UNAUTHORIZED,
                    [
                        (header::WWW_AUTHENTICATE, challenge),
                        (header::CONTENT_TYPE, "text/plain; charset=utf-8".to_string()),
                    ],
                    "Unauthorized",
                )
                    .into_response();
            }
        }
    }

    // Rewrite the URI path seen by the inner router / MCP service.
    if rewritten_path != original_path {
        let pq = match original_uri.query() {
            Some(q) => format!("{rewritten_path}?{q}"),
            None => rewritten_path.clone(),
        };
        if let Ok(uri) = pq.parse::<Uri>() {
            *req.uri_mut() = uri;
        }
    }

    let response = match state.inner.clone().oneshot(req).await {
        Ok(resp) => resp,
        Err(infallible) => match infallible {},
    };

    // MCP transport logging (mirrors MCPTransportLoggingMiddleware).
    if is_mcp_path(&original_path) {
        let status = response.status();
        let duration_ms = started.elapsed().as_secs_f64() * 1000.0;
        let session_id = response
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let request_session = headers
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        if status.as_u16() >= 300 {
            let (parts, body) = response.into_parts();
            let bytes = axum::body::to_bytes(body, MAX_ERROR_BODY_LOG_BYTES * 4)
                .await
                .unwrap_or_default();
            let truncated = bytes.len() > MAX_ERROR_BODY_LOG_BYTES;
            let snippet = String::from_utf8_lossy(&bytes[..bytes.len().min(MAX_ERROR_BODY_LOG_BYTES)])
                .trim()
                .to_string();
            tracing::warn!(
                method = %method,
                path = %original_path,
                status_code = status.as_u16(),
                duration_ms,
                client = client.as_deref(),
                mcp_session_id = request_session.as_deref(),
                response_mcp_session_id = session_id.as_deref(),
                project_id = project_id.as_deref(),
                response_body = snippet,
                response_body_truncated = truncated,
                "MCP transport request failed"
            );
            Response::from_parts(parts, Body::from(bytes))
        } else {
            tracing::info!(
                method = %method,
                path = %original_path,
                status_code = status.as_u16(),
                duration_ms,
                client = client.as_deref(),
                mcp_session_id = request_session.as_deref(),
                response_mcp_session_id = session_id.as_deref(),
                project_id = project_id.as_deref(),
                "MCP transport request completed"
            );
            response
        }
    } else {
        response
    }
}

/// Start the streamable-HTTP server on `host:port`.
pub async fn serve_http(
    server: DremioMcpServer,
    host: String,
    port: u16,
    disable_dns_rebinding_protection: bool,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> anyhow::Result<()> {
    let app = build_app(server, disable_dns_rebinding_protection);
    let addr = format!("{host}:{port}");
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .map_err(|e| anyhow::anyhow!("Unable to bind {addr}: {e}"))?;
    tracing::info!("Dremio MCP server listening on http://{addr}/mcp");
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        let _ = shutdown.changed().await;
    })
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_project_id_paths() {
        assert_eq!(
            parse_project_id_path("/mcp/1234"),
            Some(("1234".to_string(), "".to_string()))
        );
        assert_eq!(
            parse_project_id_path("/mcp/11111111-2222-3333-4444-555555555555/messages"),
            Some((
                "11111111-2222-3333-4444-555555555555".to_string(),
                "/messages".to_string()
            ))
        );
        assert_eq!(parse_project_id_path("/mcp"), None);
        assert_eq!(parse_project_id_path("/mcp/"), None);
    }
}
