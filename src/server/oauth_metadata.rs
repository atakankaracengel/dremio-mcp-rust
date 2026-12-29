// Ported from dremio/dremio-mcp (https://github.com/dremio/dremio-mcp),
// Copyright 2025 Dremio Corporation, licensed under the Apache License, Version 2.0.
// Modified and re-implemented in Rust; see LICENSE and NOTICE.

use crate::settings::Settings;
use serde_json::{json, Value};

/// Mirrors `request_base_url(request)`: uses `auth_resource_uri_override` when
/// set, otherwise scheme + host derived from the request without trusting
/// forwarded headers.
pub fn request_base_url(
    settings: &Settings,
    scheme: &str,
    host_header: Option<&str>,
) -> String {
    if let Some(override_uri) = settings
        .dremio
        .as_ref()
        .and_then(|d| d.auth_resource_uri_override.as_ref())
        .filter(|s| !s.is_empty())
    {
        return override_uri.trim_end_matches('/').to_string();
    }
    let host = host_header
        .map(|h| h.to_string())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "localhost".to_string());
    format!("{}://{}", scheme, host).trim_end_matches('/').to_string()
}

pub fn normalize_resource_path(path: Option<&str>) -> String {
    match path {
        Some(p) if !p.is_empty() => {
            let with_slash = format!("/{}", p.trim_start_matches('/'));
            let trimmed = with_slash.trim_end_matches('/');
            if trimmed.is_empty() {
                "/".to_string()
            } else {
                trimmed.to_string()
            }
        }
        _ => "/mcp".to_string(),
    }
}

/// Mirrors `protected_resource_path_from_request(request, resource_path)`
/// where `suffix_from_url` is the wildcard suffix of the well-known URL (may
/// be empty).
pub fn protected_resource_path(resource_path: Option<&str>, suffix_from_url: &str) -> Option<String> {
    if let Some(p) = resource_path.filter(|p| !p.is_empty()) {
        return Some(p.to_string());
    }
    if !suffix_from_url.is_empty() {
        Some(suffix_from_url.trim_start_matches('/').to_string())
    } else {
        None
    }
}

/// RFC 9728 protected resource metadata.
pub fn build_protected_resource_metadata(
    _settings: &Settings,
    base: &str,
    resource_path: Option<&str>,
) -> Value {
    let normalized = normalize_resource_path(resource_path);
    json!({
        "resource": format!("{base}{normalized}"),
        "authorization_servers": [base],
    })
}

/// RFC 8414 authorization server metadata (trailing slash stripped from issuer).
pub fn build_authorization_server_metadata(settings: &Settings) -> Option<Value> {
    let dremio = settings.dremio.as_ref()?;
    let issuer = dremio.auth_issuer_uri()?;
    let (auth, tok, reg) = dremio.auth_endpoints()?;
    Some(json!({
        "issuer": issuer.trim_end_matches('/'),
        "authorization_endpoint": auth,
        "token_endpoint": tok,
        "registration_endpoint": reg,
        "scopes_supported": ["dremio.all", "offline_access"],
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none"],
    }))
}

/// Build the `WWW-Authenticate` header value for a 401 response:
/// `Bearer resource_metadata="<base>/.well-known/oauth-protected-resource<normalized path>"[, error="invalid_token"]`.
pub fn www_authenticate_challenge(
    _settings: &Settings,
    base: &str,
    resource_path: &str,
    has_bearer_token: bool,
) -> String {
    let normalized = normalize_resource_path(Some(resource_path));
    let metadata_url = format!("{base}/.well-known/oauth-protected-resource{normalized}");
    let mut value = format!("Bearer resource_metadata=\"{metadata_url}\"");
    if has_bearer_token {
        value.push_str(", error=\"invalid_token\"");
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_paths() {
        assert_eq!(normalize_resource_path(None), "/mcp");
        assert_eq!(normalize_resource_path(Some("")), "/mcp");
        assert_eq!(normalize_resource_path(Some("mcp/1234")), "/mcp/1234");
        assert_eq!(normalize_resource_path(Some("/mcp/1234/")), "/mcp/1234");
        assert_eq!(normalize_resource_path(Some("/")), "/");
    }

    #[test]
    fn protected_resource_path_from_suffix() {
        assert_eq!(protected_resource_path(None, ""), None);
        assert_eq!(
            protected_resource_path(None, "mcp/1234"),
            Some("mcp/1234".to_string())
        );
        assert_eq!(
            protected_resource_path(Some("mcp/x"), "ignored"),
            Some("mcp/x".to_string())
        );
    }
}
