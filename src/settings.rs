// Ported from dremio/dremio-mcp (https://github.com/dremio/dremio-mcp),
// Copyright 2025 Dremio Corporation, licensed under the Apache License, Version 2.0.
// Modified and re-implemented in Rust; see LICENSE and NOTICE.

use crate::tool_type::ToolType;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{OnceLock, RwLock};

fn default_log_level() -> Option<String> {
    Some("INFO".to_string())
}

fn default_polling_interval() -> Option<f64> {
    Some(1.0)
}

fn default_job_timeout_secs() -> Option<f64> {
    Some(600.0)
}

fn default_max_retries() -> Option<u32> {
    Some(20)
}

fn default_initial_delay() -> Option<f64> {
    Some(1.0)
}

fn default_max_delay() -> Option<f64> {
    Some(60.0)
}

fn default_backoff_multiplier() -> Option<f64> {
    Some(2.0)
}

fn default_max_result_bytes() -> Option<i64> {
    Some(204_800)
}

fn default_search_top_n() -> Option<usize> {
    Some(10)
}

fn default_jwks_token_expiry_buffer_secs() -> i64 {
    60
}

fn default_metrics_enabled() -> Option<bool> {
    Some(true)
}

fn default_metrics_port() -> Option<u16> {
    Some(9091)
}

/// Configuration for talking to a Dremio cluster.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Dremio {
    #[serde(default)]
    pub uri: String,
    #[serde(rename = "pat", alias = "raw_pat", default, skip_serializing_if = "Option::is_none")]
    pub pat: Option<String>,
    #[serde(
        rename = "project_id",
        alias = "raw_project_id",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub project_id: Option<String>,
    #[serde(
        alias = "enable_experimental",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub enable_search: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth2: Option<OAuth2>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_dml: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extract_org_id_from_jwt: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_issuer_uri_override: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_resource_uri_override: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jwks_uri: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub implicit_pat_exchange: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jwks_cache_lifespan: Option<i64>,
    #[serde(default = "default_jwks_token_expiry_buffer_secs")]
    pub jwks_token_expiry_buffer_secs: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wlm: Option<Wlm>,
    #[serde(default = "default_max_result_bytes", skip_serializing_if = "Option::is_none")]
    pub max_result_bytes: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api: Option<ApiSettings>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metrics: Option<MetricsSettings>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable_remote_tools: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable_semantic_layer: Option<bool>,
    #[serde(
        rename = "search_topN",
        alias = "search_topn",
        alias = "searchtop_n",
        default = "default_search_top_n",
        skip_serializing_if = "Option::is_none"
    )]
    pub search_top_n: Option<usize>,
}

impl Dremio {
    /// Resolve a `uri` value the same way Python's `_resolve_dremio_uri` does:
    /// cloud shorthands map to their API endpoints; everything else is trimmed
    /// of trailing slashes.
    pub fn resolve_uri(uri: &str) -> Result<String> {
        let trimmed = uri.trim();
        match trimmed.to_ascii_uppercase().as_str() {
            "PROD" => Ok("https://api.dremio.cloud".to_string()),
            "PRODEMEA" => Ok("https://api.eu.dremio.cloud".to_string()),
            _ => {
                let parsed = url::Url::parse(trimmed)
                    .with_context(|| format!("Invalid Dremio URI: {trimmed}"))?;
                if !matches!(parsed.scheme(), "http" | "https") {
                    anyhow::bail!("Dremio URI must be http(s): {trimmed}");
                }
                Ok(trimmed.trim_end_matches('/').to_string())
            }
        }
    }

    pub fn validate_uri(&mut self) -> Result<()> {
        self.uri = Self::resolve_uri(&self.uri)?;
        Ok(())
    }

    /// Resolve a PAT that starts with `@` by reading the referenced file.
    pub fn resolved_pat(&self) -> Option<String> {
        let raw = self.pat.as_ref()?;
        if let Some(path) = raw.strip_prefix('@') {
            let expanded = expand_tilde(path);
            match std::fs::read_to_string(&expanded) {
                Ok(content) => Some(content.trim().to_string()),
                Err(e) => {
                    tracing::warn!("Unable to read PAT file {}: {e}", expanded.display());
                    None
                }
            }
        } else {
            Some(raw.clone())
        }
    }

    pub fn project_id(&self) -> Option<String> {
        self.project_id
            .as_ref()
            .filter(|p| !p.trim().is_empty())
            .cloned()
    }

    pub fn is_cloud(&self) -> bool {
        self.project_id().is_some()
    }

    pub fn oauth_configured(&self) -> bool {
        self.oauth2.is_some()
    }

    pub fn oauth_supported(&self) -> bool {
        self.is_cloud()
    }

    pub fn auth_issuer_uri(&self) -> Option<String> {
        if let Some(over) = self.auth_issuer_uri_override.as_ref().filter(|s| !s.is_empty()) {
            return Some(over.clone());
        }
        if !self.is_cloud() {
            tracing::error!("Oauth not supported for non-cloud instances");
            return None;
        }
        let parsed = url::Url::parse(&self.uri).ok()?;
        let host = parsed.host_str()?;
        let new_host = if let Some(rest) = host.strip_prefix("api.") {
            format!("login.{rest}")
        } else {
            host.to_string()
        };
        let mut out = parsed.clone();
        out.set_host(Some(&new_host)).ok()?;
        Some(out.as_str().trim_end_matches('/').to_string())
    }

    /// Returns `(authorize, token, register)` endpoints.
    pub fn auth_endpoints(&self) -> Option<(String, String, String)> {
        let issuer = self.auth_issuer_uri()?;
        let issuer = issuer.trim_end_matches('/');
        Some((
            format!("{issuer}/oauth/authorize"),
            format!("{issuer}/oauth/token"),
            format!("{issuer}/oauth/register"),
        ))
    }

    pub fn get(&self, key: &str) -> Value {
        let v = serde_json::to_value(self).unwrap_or(Value::Null);
        v.get(key).cloned().unwrap_or(Value::Null)
    }

    pub fn enable_search(&self) -> bool {
        crate::api::feature_flags::bool_flag("dremio.enable_search", self.enable_search.unwrap_or(false))
    }
    pub fn allow_dml(&self) -> bool {
        crate::api::feature_flags::bool_flag("dremio.allow_dml", self.allow_dml.unwrap_or(false))
    }
    pub fn enable_remote_tools(&self) -> bool {
        crate::api::feature_flags::bool_flag("dremio.enable_remote_tools", self.enable_remote_tools.unwrap_or(true))
    }
    pub fn enable_semantic_layer(&self) -> bool {
        crate::api::feature_flags::bool_flag("dremio.enable_semantic_layer", self.enable_semantic_layer.unwrap_or(false))
    }
    pub fn extract_org_id_from_jwt(&self) -> bool {
        self.extract_org_id_from_jwt.unwrap_or(false)
    }
    pub fn implicit_pat_exchange(&self) -> bool {
        self.implicit_pat_exchange.unwrap_or(true)
    }
    pub fn jwks_cache_lifespan(&self) -> i64 {
        self.jwks_cache_lifespan.unwrap_or(3600)
    }
    pub fn jwks_token_expiry_buffer_secs(&self) -> i64 {
        crate::api::feature_flags::int_flag(
            "dremio.jwks_token_expiry_buffer_secs",
            self.jwks_token_expiry_buffer_secs,
        )
    }
    pub fn max_result_bytes(&self) -> i64 {
        crate::api::feature_flags::int_flag(
            "dremio.max_result_bytes",
            self.max_result_bytes.unwrap_or(204_800),
        )
    }
    pub fn search_top_n(&self) -> usize {
        crate::api::feature_flags::int_flag(
            "dremio.search_topN",
            self.search_top_n.unwrap_or(10) as i64,
        )
        .max(0) as usize
    }
    pub fn polling_interval(&self) -> f64 {
        let configured = self
            .api
            .as_ref()
            .and_then(|a| a.polling_interval)
            .unwrap_or(1.0);
        crate::api::feature_flags::float_flag("dremio.api.polling_interval", configured)
    }
    /// Maximum time (seconds) to wait for a SQL job before cancelling it.
    /// `0` disables the timeout. Defaults to 600 seconds.
    pub fn job_timeout_secs(&self) -> f64 {
        let configured = self
            .api
            .as_ref()
            .and_then(|a| a.job_timeout_secs)
            .unwrap_or(600.0);
        crate::api::feature_flags::float_flag("dremio.api.job_timeout_secs", configured)
    }
    pub fn http_retry(&self) -> HttpRetry {
        let base = self
            .api
            .as_ref()
            .and_then(|a| a.http_retry.clone())
            .unwrap_or_default();
        HttpRetry {
            max_retries: Some(
                crate::api::feature_flags::int_flag(
                    "dremio.api.http_retry.max_retries",
                    base.max_retries() as i64,
                )
                .max(0) as u32,
            ),
            initial_delay: Some(crate::api::feature_flags::float_flag(
                "dremio.api.http_retry.initial_delay",
                base.initial_delay(),
            )),
            max_delay: Some(crate::api::feature_flags::float_flag(
                "dremio.api.http_retry.max_delay",
                base.max_delay(),
            )),
            backoff_multiplier: Some(crate::api::feature_flags::float_flag(
                "dremio.api.http_retry.backoff_multiplier",
                base.backoff_multiplier(),
            )),
        }
    }
    pub fn engine_name(&self) -> Option<String> {
        self.wlm
            .as_ref()
            .and_then(|w| w.engine_name.clone())
            .filter(|s| !s.is_empty())
    }
    pub fn prometheus_metrics_enabled(&self) -> bool {
        self.metrics
            .as_ref()
            .and_then(|m| m.enabled)
            .unwrap_or(true)
    }
    pub fn prometheus_metrics_port(&self) -> Option<u16> {
        self.metrics
            .as_ref()
            .map(|m| m.port.unwrap_or(9091))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct OAuth2 {
    pub client_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dremio_user_identifier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expiry: Option<String>,
}

impl OAuth2 {
    pub fn has_expired(&self) -> bool {
        match self.expiry.as_ref().and_then(|e| chrono::DateTime::parse_from_rfc3339(e).ok()) {
            Some(dt) => dt.with_timezone(&chrono::Utc) < chrono::Utc::now(),
            None => false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Wlm {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetricsSettings {
    #[serde(default = "default_metrics_enabled", skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default = "default_metrics_port", skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
}

impl Default for MetricsSettings {
    fn default() -> Self {
        Self {
            enabled: default_metrics_enabled(),
            port: default_metrics_port(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HttpRetry {
    #[serde(default = "default_max_retries", skip_serializing_if = "Option::is_none")]
    pub max_retries: Option<u32>,
    #[serde(default = "default_initial_delay", skip_serializing_if = "Option::is_none")]
    pub initial_delay: Option<f64>,
    #[serde(default = "default_max_delay", skip_serializing_if = "Option::is_none")]
    pub max_delay: Option<f64>,
    #[serde(default = "default_backoff_multiplier", skip_serializing_if = "Option::is_none")]
    pub backoff_multiplier: Option<f64>,
}

impl Default for HttpRetry {
    fn default() -> Self {
        Self {
            max_retries: default_max_retries(),
            initial_delay: default_initial_delay(),
            max_delay: default_max_delay(),
            backoff_multiplier: default_backoff_multiplier(),
        }
    }
}

impl HttpRetry {
    pub fn max_retries(&self) -> u32 {
        self.max_retries.unwrap_or(20)
    }
    pub fn initial_delay(&self) -> f64 {
        self.initial_delay.unwrap_or(1.0)
    }
    pub fn max_delay(&self) -> f64 {
        self.max_delay.unwrap_or(60.0)
    }
    pub fn backoff_multiplier(&self) -> f64 {
        self.backoff_multiplier.unwrap_or(2.0)
    }
    /// Python: `initial_delay * (backoff_multiplier ** attempt_number)`.
    pub fn config_delay(&self, attempt: u32) -> f64 {
        self.initial_delay() * self.backoff_multiplier().powi(attempt as i32)
    }
    /// Python clamps with `min(delay, max_delay)`; when Retry-After is valid,
    /// `delay = min(config_delay, retry_after)`.
    pub fn delay(&self, attempt: u32, retry_after: Option<&str>) -> f64 {
        let mut delay = self.config_delay(attempt);
        if let Some(ra) = retry_after {
            if let Ok(secs) = ra.trim().parse::<i64>() {
                delay = delay.min(secs as f64);
            }
        }
        delay.min(self.max_delay())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_retry: Option<HttpRetry>,
    #[serde(default = "default_polling_interval", skip_serializing_if = "Option::is_none")]
    pub polling_interval: Option<f64>,
    /// Maximum seconds to wait for a SQL job before cancelling it; `0` = no timeout.
    #[serde(default = "default_job_timeout_secs", skip_serializing_if = "Option::is_none")]
    pub job_timeout_secs: Option<f64>,
}

impl Default for ApiSettings {
    fn default() -> Self {
        Self {
            http_retry: Some(HttpRetry::default()),
            polling_interval: default_polling_interval(),
            job_timeout_secs: default_job_timeout_secs(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolsConfig {
    #[serde(default)]
    pub server_mode: ToolType,
}

impl Default for ToolsConfig {
    fn default() -> Self {
        Self {
            server_mode: ToolType::FOR_SELF,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct LaunchDarkly {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sdk_key: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Prometheus {
    pub uri: String,
    #[serde(default)]
    pub token: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default = "default_log_level", skip_serializing_if = "Option::is_none")]
    pub log_level: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loggers: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dremio: Option<Dremio>,
    #[serde(default)]
    pub tools: ToolsConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launchdarkly: Option<LaunchDarkly>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prometheus: Option<Prometheus>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            log_level: default_log_level(),
            loggers: None,
            dremio: None,
            tools: ToolsConfig::default(),
            launchdarkly: None,
            prometheus: None,
        }
    }
}

impl Settings {
    pub fn dremio(&self) -> Option<&Dremio> {
        self.dremio.as_ref()
    }

    pub fn normalized(mut self) -> Result<Settings> {
        if let Some(dremio) = self.dremio.as_mut() {
            dremio.validate_uri()?;
            // Python field default: if explicit None it stays None; our struct
            // has defaults filled by serde only when missing.
        }
        Ok(self)
    }

    /// Return a copy with request-scoped overrides applied. `pat` and
    /// `project_id` mirror the Python `secured` decorator / legacy on-prem
    /// patch (only override the PAT for cloud deployments when `is_cloud_override_only`).
    pub fn with_request_overrides(
        &self,
        pat: Option<String>,
        project_id: Option<String>,
        pat_override_only_when_cloud: bool,
    ) -> Settings {
        let mut out = self.clone();
        if let Some(dremio) = out.dremio.as_mut() {
            if let Some(p) = pat {
                if !pat_override_only_when_cloud || dremio.is_cloud() {
                    dremio.pat = Some(p);
                }
            }
            if let Some(pid) = project_id {
                if !pid.is_empty() {
                    dremio.project_id = Some(pid);
                }
            }
        }
        out
    }
}

pub fn expand_tilde(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    }
    PathBuf::from(path)
}

/// `~/.config/dremioai/config.yaml` (or `$XDG_CONFIG_HOME/dremioai/config.yaml`).
pub fn default_config_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")).join(".config"));
    base.join("dremioai").join("config.yaml")
}

fn parse_dotenv(path: &Path) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let Ok(content) = std::fs::read_to_string(path) else {
        return out;
    };
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        if let Some((k, v)) = line.split_once('=') {
            let k = k.trim().to_string();
            let mut v = v.trim().to_string();
            if (v.starts_with('"') && v.ends_with('"')) || (v.starts_with('\'') && v.ends_with('\'')) {
                v = v[1..v.len() - 1].to_string();
            }
            out.entry(k).or_insert(v);
        }
    }
    out
}

fn env_value_as_json(raw: &str) -> Value {
    match serde_yaml::from_str::<serde_yaml::Value>(raw) {
        Ok(yaml) => serde_json::to_value(yaml).unwrap_or_else(|_| Value::String(raw.to_string())),
        Err(_) => Value::String(raw.to_string()),
    }
}

fn set_nested(root: &mut Value, segments: &[String], value: Value) {
    if segments.is_empty() {
        *root = value;
        return;
    }
    if !root.is_object() {
        *root = Value::Object(serde_json::Map::new());
    }
    let obj = root.as_object_mut().expect("object");
    if segments.len() == 1 {
        obj.insert(segments[0].clone(), value);
        return;
    }
    // Try exact key, then case-insensitive existing key, else insert new.
    let key = segments[0].clone();
    let existing = obj
        .keys()
        .find(|k| k.eq_ignore_ascii_case(&key))
        .cloned()
        .unwrap_or(key);
    let child = obj.entry(existing).or_insert(Value::Object(serde_json::Map::new()));
    set_nested(child, &segments[1..], value);
}

fn apply_env_overrides(mut value: Value, dotenv: &HashMap<String, String>) -> Value {
    let mut vars: Vec<(String, String)> = Vec::new();
    for (k, v) in std::env::vars() {
        vars.push((k, v));
    }
    for (k, v) in dotenv {
        if !std::env::vars().any(|(ek, _)| ek == *k) {
            vars.push((k.clone(), v.clone()));
        }
    }
    // Deterministic ordering so nested keys resolve consistently.
    vars.sort_by(|a, b| a.0.cmp(&b.0));
    for (k, v) in vars {
        let Some(rest) = k.strip_prefix("DREMIOAI_") else {
            continue;
        };
        if rest.is_empty() {
            continue;
        }
        let segments: Vec<String> = rest
            .split("__")
            .map(|s| s.to_ascii_lowercase())
            .collect();
        // Legacy/top-level alias mapping matching pydantic-settings behaviour:
        // DREMIOAI_DREMIO__URI etc. map directly.
        set_nested(&mut value, &segments, env_value_as_json(&v));
    }
    value
}

/// Build settings from YAML text, `.env` and environment variables
/// (env > dotenv > YAML, mirroring pydantic-settings source order).
pub fn settings_from_sources(yaml_text: Option<&str>, dotenv: &HashMap<String, String>) -> Result<Settings> {
    let base: Value = match yaml_text {
        Some(text) if !text.trim().is_empty() => {
            let cleaned = text.trim_start_matches('\u{feff}');
            let yaml: serde_yaml::Value =
                serde_yaml::from_str(cleaned).context("Invalid YAML configuration")?;
            if yaml.is_null() {
                Value::Object(serde_json::Map::new())
            } else {
                serde_json::to_value(yaml).context("Unable to convert YAML configuration")?
            }
        }
        _ => Value::Object(serde_json::Map::new()),
    };
    let merged = apply_env_overrides(base, dotenv);
    let mut settings: Settings =
        serde_json::from_value(merged).context("Invalid configuration")?;
    settings = settings.normalized()?;
    Ok(settings)
}

pub fn load_settings(cfg: Option<&Path>) -> Result<(Settings, PathBuf)> {
    let path = cfg.map(PathBuf::from).unwrap_or_else(default_config_path);
    let yaml_text = if path.exists() {
        Some(std::fs::read_to_string(&path).with_context(|| format!("Reading {}", path.display()))?)
    } else {
        None
    };
    let dotenv = parse_dotenv(Path::new(".env"));
    let settings = settings_from_sources(yaml_text.as_deref(), &dotenv)?;
    Ok((settings, path))
}

// ---------------------------------------------------------------------------
// Global settings state
// ---------------------------------------------------------------------------

static GLOBAL_SETTINGS: OnceLock<RwLock<Settings>> = OnceLock::new();
static CONFIG_PATH: OnceLock<RwLock<Option<PathBuf>>> = OnceLock::new();

pub fn global_settings() -> &'static RwLock<Settings> {
    GLOBAL_SETTINGS.get_or_init(|| RwLock::new(Settings::default()))
}

pub fn set_configured_config_path(path: Option<PathBuf>) {
    let lock = CONFIG_PATH.get_or_init(|| RwLock::new(None));
    *lock.write().unwrap_or_else(|e| e.into_inner()) = path;
}

pub fn configured_config_path() -> Option<PathBuf> {
    CONFIG_PATH
        .get()
        .and_then(|l| l.read().ok().and_then(|g| g.clone()))
}

pub fn set_base_settings(settings: Settings) {
    let lock = global_settings();
    let mut guard = lock.write().unwrap_or_else(|e| e.into_inner());
    *guard = settings;
}

pub fn base_settings() -> Settings {
    let lock = global_settings();
    let guard = lock.read().unwrap_or_else(|e| e.into_inner());
    guard.clone()
}

/// Configure using the default config file (creating an empty one if missing),
/// mirroring `settings.configure(cfg)`.
pub fn configure(cfg: Option<&Path>) -> Result<Settings> {
    let path = cfg.map(PathBuf::from).unwrap_or_else(default_config_path);
    if !path.exists() {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).ok();
        }
        std::fs::File::create(&path).ok();
    }
    let (settings, _) = load_settings(Some(&path))?;
    crate::api::feature_flags::initialize(
        settings
            .launchdarkly
            .as_ref()
            .and_then(|l| l.sdk_key.as_deref()),
    );
    set_configured_config_path(Some(path));
    set_base_settings(settings.clone());
    Ok(settings)
}

/// Get current settings; lazily configure the default config file.
pub fn instance() -> Settings {
    let current = base_settings();
    // Consider unconfigured if nothing meaningful has been set.
    if current.dremio.is_none()
        && std::env::vars().any(|(k, _)| k.starts_with("DREMIOAI_"))
    {
        if let Ok((settings, _)) = load_settings(None) {
            set_base_settings(settings.clone());
            return settings;
        }
    }
    if current.dremio.is_none() {
        let path = default_config_path();
        if path.exists() {
            if let Ok((settings, _)) = load_settings(Some(&path)) {
                set_base_settings(settings.clone());
                return settings;
            }
        }
    }
    current
}

/// Serialize settings to YAML (optionally redacting secrets for dry runs).
pub fn write_settings(cfg: Option<&Path>, settings: &Settings, dry_run: bool) -> Result<Option<String>> {
    let mut value = serde_yaml::to_value(settings)?;
    if dry_run {
        redact_secrets(&mut value, None);
    }
    let rendered = serde_yaml::to_string(&value)?;
    if dry_run {
        return Ok(Some(rendered));
    }
    let path = cfg.map(PathBuf::from).unwrap_or_else(default_config_path);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    std::fs::write(&path, rendered).with_context(|| format!("Writing {}", path.display()))?;
    Ok(None)
}

fn redact_secrets(value: &mut serde_yaml::Value, key: Option<&str>) {
    const SECRET_KEYS: &[&str] = &["pat", "token", "refresh_token", "sdk_key", "api_key", "client_secret", "secret_access_key"];
    match value {
        serde_yaml::Value::Mapping(map) => {
            let keys: Vec<serde_yaml::Value> = map.keys().cloned().collect();
            for k in keys {
                let key_name = k.as_str().map(|s| s.to_string());
                if let Some(v) = map.get_mut(&k) {
                    redact_secrets(v, key_name.as_deref());
                }
            }
        }
        serde_yaml::Value::Sequence(seq) => {
            for v in seq {
                redact_secrets(v, key);
            }
        }
        serde_yaml::Value::String(s) => {
            if let Some(name) = key {
                if SECRET_KEYS.contains(&name) && !s.is_empty() && !s.starts_with('@') {
                    *s = "<redacted>".to_string();
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_cloud_uri() {
        assert_eq!(Dremio::resolve_uri("prod").unwrap(), "https://api.dremio.cloud");
        assert_eq!(Dremio::resolve_uri("PRODEMEA").unwrap(), "https://api.eu.dremio.cloud");
        assert_eq!(
            Dremio::resolve_uri("https://dremio.example.com:9047/").unwrap(),
            "https://dremio.example.com:9047"
        );
    }

    #[test]
    fn parses_yaml_config() {
        let yaml = r#"
log_level: DEBUG
dremio:
  uri: https://dremio.example.com:9047
  pat: secret
  project_id: 11111111-2222-3333-4444-555555555555
  search_topN: 5
  metrics:
    enabled: true
    port: 9091
tools:
  server_mode: FOR_SELF,FOR_DATA_PATTERNS
prometheus:
  uri: http://localhost:8428
  token: tok
"#;
        let s = settings_from_sources(Some(yaml), &HashMap::new()).unwrap();
        let d = s.dremio.as_ref().unwrap();
        assert_eq!(d.uri, "https://dremio.example.com:9047");
        assert_eq!(d.pat.as_deref(), Some("secret"));
        assert_eq!(d.project_id(), Some("11111111-2222-3333-4444-555555555555".to_string()));
        assert!(d.is_cloud());
        assert_eq!(d.search_top_n(), 5);
        assert_eq!(
            s.tools.server_mode,
            ToolType::FOR_SELF.union(ToolType::FOR_DATA_PATTERNS)
        );
        assert_eq!(s.prometheus.unwrap().uri, "http://localhost:8428");
    }

    #[test]
    fn auth_issuer_rewrites_api_host() {
        let d = Dremio {
            uri: "https://api.eu.dremio.cloud".into(),
            pat: None,
            project_id: Some("pid".into()),
            enable_search: None,
            oauth2: None,
            allow_dml: None,
            extract_org_id_from_jwt: None,
            auth_issuer_uri_override: None,
            auth_resource_uri_override: None,
            jwks_uri: None,
            implicit_pat_exchange: None,
            jwks_cache_lifespan: None,
            jwks_token_expiry_buffer_secs: 60,
            wlm: None,
            max_result_bytes: None,
            api: None,
            metrics: None,
            enable_remote_tools: None,
            enable_semantic_layer: None,
            search_top_n: None,
        };
        assert_eq!(d.auth_issuer_uri().as_deref(), Some("https://login.eu.dremio.cloud"));
    }

    #[test]
    fn retry_delay_matches_python() {
        let r = HttpRetry::default();
        assert_eq!(r.config_delay(0), 1.0);
        assert_eq!(r.config_delay(3), 8.0);
        assert_eq!(r.delay(3, Some("5")), 5.0);
        assert_eq!(r.delay(10, None), 60.0);
    }

    #[test]
    fn reads_pat_from_file() {
        let dir = std::env::temp_dir().join(format!("dremio-mcp-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("token.txt");
        std::fs::write(&file, "  tok-123\n").unwrap();
        let mut d = Dremio {
            uri: "http://localhost:9047".into(),
            pat: Some(format!("@{}", file.display())),
            project_id: None,
            enable_search: None,
            oauth2: None,
            allow_dml: None,
            extract_org_id_from_jwt: None,
            auth_issuer_uri_override: None,
            auth_resource_uri_override: None,
            jwks_uri: None,
            implicit_pat_exchange: None,
            jwks_cache_lifespan: None,
            jwks_token_expiry_buffer_secs: 60,
            wlm: None,
            max_result_bytes: None,
            api: None,
            metrics: None,
            enable_remote_tools: None,
            enable_semantic_layer: None,
            search_top_n: None,
        };
        assert_eq!(d.resolved_pat().as_deref(), Some("tok-123"));
        d.pat = None;
        assert_eq!(d.resolved_pat(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
