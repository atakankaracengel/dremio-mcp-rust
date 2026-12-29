// Ported from dremio/dremio-mcp (https://github.com/dremio/dremio-mcp),
// Copyright 2025 Dremio Corporation, licensed under the Apache License, Version 2.0.
// Modified and re-implemented in Rust; see LICENSE and NOTICE.

use launchdarkly_server_sdk::{Client, ConfigBuilder, Context, ContextBuilder, MultiContextBuilder};
use std::sync::{Arc, OnceLock, RwLock};

static CLIENT: OnceLock<RwLock<Option<Arc<Client>>>> = OnceLock::new();
static FALLBACK_CONTEXT: OnceLock<RwLock<(Option<String>, Option<String>)>> = OnceLock::new();

tokio::task_local! {
    /// Per-request `(project_id, org_id)` used for LaunchDarkly multi-context
    /// targeting (the Rust equivalent of Python's ContextVars).
    pub static LD_CONTEXT_IDS: (Option<String>, Option<String>);
}

fn client_cell() -> &'static RwLock<Option<Arc<Client>>> {
    CLIENT.get_or_init(|| RwLock::new(None))
}

fn fallback_cell() -> &'static RwLock<(Option<String>, Option<String>)> {
    FALLBACK_CONTEXT.get_or_init(|| RwLock::new((None, None)))
}

/// Replaces the global LaunchDarkly client with one for `sdk_key`.
/// Mirrors `FeatureFlagManager.initialize(sdk_key)`.
pub fn initialize(sdk_key: Option<&str>) {
    let mut guard = client_cell().write().unwrap_or_else(|e| e.into_inner());
    *guard = None;
    let Some(key) = sdk_key.filter(|k| !k.is_empty()) else {
        return;
    };
    // SDK keys starting with '@' are token-file references resolved by settings.
    tracing::info!("Initializing LaunchDarkly client with {} byte SDK key", key.len());
    let config = match ConfigBuilder::new(key).build() {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("LaunchDarkly config error: {e}");
            return;
        }
    };
    match Client::build(config) {
        Ok(client) => {
            let client = Arc::new(client);
            client.start_with_default_executor();
            tracing::info!("LaunchDarkly client initialized successfully");
            *guard = Some(client);
        }
        Err(e) => tracing::warn!("LaunchDarkly client build error: {e}"),
    }
}

pub fn reset() {
    initialize(None);
}

pub fn set_project_id(value: Option<String>) {
    let mut guard = fallback_cell().write().unwrap_or_else(|e| e.into_inner());
    guard.0 = value;
}

pub fn set_org_id(value: Option<String>) {
    let mut guard = fallback_cell().write().unwrap_or_else(|e| e.into_inner());
    guard.1 = value;
}

fn current_ids() -> (Option<String>, Option<String>) {
    LD_CONTEXT_IDS
        .try_with(|ids| ids.clone())
        .unwrap_or_else(|_| {
            let guard = fallback_cell().read().unwrap_or_else(|e| e.into_inner());
            guard.clone()
        })
}

fn build_context(project_id: Option<&str>, org_id: Option<&str>) -> Option<Context> {
    if project_id.is_none() && org_id.is_none() {
        return ContextBuilder::new("mcp-server").build().ok();
    }
    let app = ContextBuilder::new("mcp-server").kind("application").build().ok()?;
    let mut multi = MultiContextBuilder::new();
    multi.add_context(app);
    if let Some(pid) = project_id {
        let ctx = ContextBuilder::new(pid).kind("projectId").build().ok()?;
        multi.add_context(ctx);
    }
    if let Some(oid) = org_id {
        let ctx = ContextBuilder::new(oid).kind("orgId").build().ok()?;
        multi.add_context(ctx);
    }
    multi.build().ok()
}

fn with_client_and_context<T>(default: T, f: impl FnOnce(&Client, &Context) -> T) -> T {
    let guard = client_cell().read().unwrap_or_else(|e| e.into_inner());
    let Some(client) = guard.as_ref() else {
        return default;
    };
    let (project_id, org_id) = current_ids();
    match build_context(project_id.as_deref(), org_id.as_deref()) {
        Some(context) => f(client, &context),
        None => default,
    }
}

pub fn bool_flag(key: &str, default: bool) -> bool {
    with_client_and_context(default, move |client, ctx| client.bool_variation(ctx, key, default))
}

pub fn str_flag(key: &str, default: String) -> String {
    let pass = default.clone();
    with_client_and_context(default, move |client, ctx| {
        client.str_variation(ctx, key, pass)
    })
}

pub fn float_flag(key: &str, default: f64) -> f64 {
    with_client_and_context(default, move |client, ctx| {
        client.float_variation(ctx, key, default)
    })
}

pub fn int_flag(key: &str, default: i64) -> i64 {
    with_client_and_context(default, move |client, ctx| {
        client.float_variation(ctx, key, default as f64).round() as i64
    })
}

/// Convenience for tests / callers without an active client.
pub fn get_flag(key: &str, default: bool) -> bool {
    bool_flag(key, default)
}
