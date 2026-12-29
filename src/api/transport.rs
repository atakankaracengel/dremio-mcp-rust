// Ported from dremio/dremio-mcp (https://github.com/dremio/dremio-mcp),
// Copyright 2025 Dremio Corporation, licensed under the Apache License, Version 2.0.
// Modified and re-implemented in Rust; see LICENSE and NOTICE.

use crate::settings::HttpRetry;
use serde_json::Value;
use std::sync::OnceLock;
use std::time::Duration;

/// Error returned by the HTTP layer. Mirrors aiohttp's `ClientResponseError`
/// (HTTP status + message) plus a deserialization variant.
#[derive(Debug, Clone, thiserror::Error)]
pub enum ApiError {
    /// Mirrors aiohttp's `ClientResponseError`: `Display` renders
    /// `"{status}, message='{reason}', url='{url}'"` so error text matches the
    /// Python original's surfaced messages.
    #[error("{status}, message='{reason}', url='{url}'")]
    Http {
        status: u16,
        reason: String,
        url: String,
        body: String,
    },
    #[error("{0}")]
    Deserialization(String),
    #[error("{0}")]
    Transport(String),
    #[error("{0}")]
    Config(String),
}

impl ApiError {
    /// Python's ai_tools error format: `f"HTTP {e.status} {e.message}"`
    /// where `e.message` is the reason phrase (no response body).
    pub fn http_status_message(status: u16, reason: &str) -> String {
        format!("HTTP {status} {reason}")
    }
}

impl ApiError {
    pub fn status(&self) -> Option<u16> {
        match self {
            ApiError::Http { status, .. } => Some(*status),
            _ => None,
        }
    }
    pub fn is_deserialization(&self) -> bool {
        matches!(self, ApiError::Deserialization(_))
    }
    pub fn is_http(&self) -> bool {
        matches!(self, ApiError::Http { .. })
    }
}

static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();

pub fn http_client() -> &'static reqwest::Client {
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(300))
            .connect_timeout(Duration::from_secs(30))
            .user_agent("dremio-mcp-rust/0.1.0")
            .build()
            .expect("unable to build HTTP client")
    })
}

/// Default retry policy used when settings do not specify one.
pub fn default_http_retry() -> HttpRetry {
    HttpRetry::default()
}

fn reason_phrase(status: u16) -> &'static str {
    http::StatusCode::from_u16(status)
        .ok()
        .and_then(|s| s.canonical_reason())
        .unwrap_or("")
}

pub struct RequestSpec<'a> {
    pub method: reqwest::Method,
    pub url: String,
    pub token: &'a str,
    pub params: &'a [(String, String)],
    pub body: Option<&'a Value>,
    pub retry: &'a HttpRetry,
    /// Optional form-encoded body (takes precedence over `body`).
    pub form: Option<&'a [(String, String)]>,
    /// When true, the response body is returned as raw text without JSON parsing.
    pub raw_text: bool,
}

impl<'a> RequestSpec<'a> {
    pub fn get(url: String, token: &'a str, retry: &'a HttpRetry) -> Self {
        Self {
            method: reqwest::Method::GET,
            url,
            token,
            params: &[],
            body: None,
            retry,
            form: None,
            raw_text: false,
        }
    }
    pub fn post(url: String, token: &'a str, retry: &'a HttpRetry) -> Self {
        Self {
            method: reqwest::Method::POST,
            url,
            token,
            params: &[],
            body: None,
            retry,
            form: None,
            raw_text: false,
        }
    }
    pub fn params(mut self, params: &'a [(String, String)]) -> Self {
        self.params = params;
        self
    }
    pub fn body(mut self, body: Option<&'a Value>) -> Self {
        self.body = body;
        self
    }
    pub fn raw_text(mut self) -> Self {
        self.raw_text = true;
        self
    }
}

/// Send a request with the same 429 retry semantics as the Python transport:
/// up to `max_retries + 1` attempts, sleeping `min(config_delay, Retry-After, max_delay)`
/// between attempts.
pub async fn send(spec: RequestSpec<'_>) -> Result<Value, ApiError> {
    let client = http_client();
    let max_retries = spec.retry.max_retries();
    let mut attempt: u32 = 0;
    loop {
        let mut url = reqwest::Url::parse(&spec.url)
            .map_err(|e| ApiError::Transport(format!("Invalid URL {}: {e}", spec.url)))?;
        if !spec.params.is_empty() {
            url.query_pairs_mut().extend_pairs(spec.params);
        }
        let mut req = client.request(spec.method.clone(), url.clone());
        if !spec.token.is_empty() {
            req = req.bearer_auth(spec.token);
        }
        req = req.header("content-type", "application/json");
        if let Some(form) = spec.form {
            req = req.form(form);
        } else if let Some(body) = spec.body {
            req = req.json(body);
        }
        let response = req
            .send()
            .await
            .map_err(|e| ApiError::Transport(format!("{e}")))?;
        let status = response.status();
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS && attempt < max_retries {
            let retry_after = response
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string());
            let delay = spec.retry.delay(attempt, retry_after.as_deref());
            tracing::warn!(
                "Rate limited (429) on {} {}. Retry {}/{} after {:.2}s",
                spec.method,
                spec.url,
                attempt + 1,
                max_retries,
                delay
            );
            attempt += 1;
            tokio::time::sleep(Duration::from_secs_f64(delay.max(0.0))).await;
            continue;
        }
        let code = status.as_u16();
        let text = response
            .text()
            .await
            .map_err(|e| ApiError::Transport(format!("{e}")))?;
        if !status.is_success() {
            return Err(ApiError::Http {
                status: code,
                reason: reason_phrase(code).to_string(),
                url: url.to_string(),
                body: text,
            });
        }
        if spec.raw_text {
            return Ok(Value::String(text));
        }
        if text.trim().is_empty() {
            return Ok(Value::Null);
        }
        return serde_json::from_str::<Value>(&text).map_err(|e| {
            ApiError::Deserialization(format!(
                "Unable to parse JSON response: {e}; data={text}"
            ))
        });
    }
}
