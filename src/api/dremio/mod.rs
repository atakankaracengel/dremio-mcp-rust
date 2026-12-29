// Ported from dremio/dremio-mcp (https://github.com/dremio/dremio-mcp),
// Copyright 2025 Dremio Corporation, licensed under the Apache License, Version 2.0.
// Modified and re-implemented in Rust; see LICENSE and NOTICE.

pub mod ai_tools;
pub mod catalog;
pub mod engines;
pub mod projects;
pub mod search;
pub mod sql;
pub mod usage;

use crate::api::transport::{send, ApiError, RequestSpec};
use crate::settings::{Dremio, HttpRetry, Settings};
use serde_json::Value;

pub fn require_dremio(settings: &Settings) -> Result<&Dremio, ApiError> {
    settings.dremio.as_ref().ok_or_else(|| {
        ApiError::Config("Dremio connection is not properly configured: missing `dremio` section".into())
    })
}

/// Resolve the bearer token for a Dremio request, refreshing OAuth2 tokens
/// when configured and needed.
pub async fn access_token(settings: &Settings) -> Result<String, ApiError> {
    let dremio = require_dremio(settings)?;
    if dremio.oauth_supported() && dremio.oauth_configured() {
        let oauth = dremio.oauth2.as_ref().expect("checked");
        if oauth.has_expired() || dremio.pat.is_none() {
            crate::api::oauth2::ensure_access_token(settings).await?;
        }
    }
    dremio.resolved_pat().ok_or_else(|| {
        ApiError::Config(
            "Dremio connection is not properly configured. Both URI and authentication token are required."
                .into(),
        )
    })
}

pub fn retry_for(settings: &Settings) -> HttpRetry {
    settings.dremio.as_ref().map(|d| d.http_retry()).unwrap_or_default()
}

pub fn uri_for(settings: &Settings) -> Result<String, ApiError> {
    let d = require_dremio(settings)?;
    if d.uri.is_empty() {
        return Err(ApiError::Config("Dremio URI is not configured".into()));
    }
    Ok(d.uri.trim_end_matches('/').to_string())
}

/// `/v0/projects/{project_id}` for Dremio Cloud, `/api/v3` for software.
pub fn endpoint_v3(settings: &Settings) -> String {
    match settings.dremio.as_ref().and_then(|d| d.project_id()) {
        Some(pid) => format!("/v0/projects/{pid}"),
        None => "/api/v3".to_string(),
    }
}

/// `/v1/projects/{project_id}` for Dremio Cloud, `/api/v4` for software.
pub fn endpoint_ai(settings: &Settings) -> String {
    match settings.dremio.as_ref().and_then(|d| d.project_id()) {
        Some(pid) => format!("/v1/projects/{pid}"),
        None => "/api/v4".to_string(),
    }
}

pub async fn get_json(
    settings: &Settings,
    endpoint: &str,
    params: &[(String, String)],
) -> Result<Value, ApiError> {
    let uri = uri_for(settings)?;
    let token = access_token(settings).await?;
    let retry = retry_for(settings);
    send(RequestSpec::get(format!("{uri}{endpoint}"), &token, &retry).params(params)).await
}

pub async fn post_json(
    settings: &Settings,
    endpoint: &str,
    body: Option<&Value>,
    params: &[(String, String)],
) -> Result<Value, ApiError> {
    let uri = uri_for(settings)?;
    let token = access_token(settings).await?;
    let retry = retry_for(settings);
    send(
        RequestSpec::post(format!("{uri}{endpoint}"), &token, &retry)
            .params(params)
            .body(body),
    )
    .await
}

/// Split a dot-separated, optionally double-quoted path like
/// `"source"."schema"."table"` into components. Mirrors Python's
/// `csv.reader(..., delimiter=".")` usage closely enough: quoted components may
/// contain dots, doubled quotes escape a quote.
pub fn split_path(input: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    current.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                current.push(c);
            }
        } else if c == '"' {
            in_quotes = true;
        } else if c == '.' {
            parts.push(std::mem::take(&mut current));
        } else {
            current.push(c);
        }
    }
    parts.push(current);
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_path_handles_quotes() {
        assert_eq!(
            split_path(r#""source"."schema"."table""#),
            vec!["source", "schema", "table"]
        );
        assert_eq!(split_path("source.schema.table"), vec!["source", "schema", "table"]);
        assert_eq!(split_path(r#""a.b".c"#), vec!["a.b", "c"]);
    }
}
