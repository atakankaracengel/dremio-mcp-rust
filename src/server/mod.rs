// Ported from dremio/dremio-mcp (https://github.com/dremio/dremio-mcp),
// Copyright 2025 Dremio Corporation, licensed under the Apache License, Version 2.0.
// Modified and re-implemented in Rust; see LICENSE and NOTICE.

pub mod auth;
pub mod http;
pub mod mock_auth;
pub mod oauth_metadata;

use crate::api::dremio::ai_tools;
use crate::api::feature_flags;
use crate::server::auth::TokenVerifier;
use crate::server::mock_auth::{MockJwtIssuer, MockTokenVerifier};
use crate::settings::Settings;
use crate::tool_type::ToolType;
use crate::tools::{self, ToolOutcome, TOOL_SPECS};
use rmcp::model::*;
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ErrorData as McpError, ServerHandler};
use std::borrow::Cow;
use std::sync::{Arc, RwLock};

/// Request-scoped authentication context inserted by the HTTP middleware as an
/// axum request extension. rmcp exposes the request's `http::request::Parts`
/// (including these extensions) through `RequestContext.extensions`.
#[derive(Debug, Clone, Default)]
pub struct RequestAuth {
    pub token: Option<String>,
    pub project_id: Option<String>,
    pub user_id: Option<String>,
    pub org_id: Option<String>,
}

#[derive(Clone)]
pub struct DremioMcpServer {
    pub mode: ToolType,
    pub settings: Arc<RwLock<Settings>>,
    pub mock: bool,
    pub mock_issuer: Option<Arc<MockJwtIssuer>>,
    pub mock_verifier: Option<Arc<MockTokenVerifier>>,
    pub token_verifier: Option<Arc<TokenVerifier>>,
    /// True when serving streamable HTTP (Python's `FastMCPServerWithAuthToken`).
    pub http_mode: bool,
}

impl DremioMcpServer {
    pub fn new(
        mode: ToolType,
        settings: Arc<RwLock<Settings>>,
        mock: bool,
        mock_issuer: Option<Arc<MockJwtIssuer>>,
        http_mode: bool,
    ) -> Self {
        let snapshot = settings.read().map(|g| g.clone()).unwrap_or_default();
        let token_verifier = if mock {
            None
        } else {
            TokenVerifier::from_settings(&snapshot).map(Arc::new)
        };
        let mock_verifier = mock_issuer
            .clone()
            .map(|issuer| Arc::new(MockTokenVerifier::new(issuer)));
        Self {
            mode,
            settings,
            mock,
            mock_issuer,
            mock_verifier,
            token_verifier,
            http_mode,
        }
    }

    pub fn settings_snapshot(&self) -> Settings {
        let mut s = self
            .settings
            .read()
            .map(|g| g.clone())
            .unwrap_or_default();
        if self.mock {
            // Mock mode uses a minimal settings instance with no real Dremio.
            s.dremio = Some(crate::settings::Dremio {
                uri: "http://localhost:9047".into(),
                pat: Some("mock-pat".into()),
                project_id: None,
                enable_search: Some(false),
                oauth2: None,
                allow_dml: Some(false),
                extract_org_id_from_jwt: Some(false),
                auth_issuer_uri_override: None,
                auth_resource_uri_override: None,
                jwks_uri: None,
                implicit_pat_exchange: None,
                jwks_cache_lifespan: None,
                jwks_token_expiry_buffer_secs: 60,
                wlm: None,
                max_result_bytes: Some(204_800),
                api: None,
                metrics: None,
                enable_remote_tools: Some(false),
                enable_semantic_layer: Some(false),
                search_top_n: Some(10),
            });
        }
        s
    }

    fn request_auth(context: &RequestContext<RoleServer>) -> RequestAuth {
        context
            .extensions
            .get::<::http::request::Parts>()
            .and_then(|parts| parts.extensions.get::<RequestAuth>())
            .cloned()
            .unwrap_or_default()
    }

    /// Effective settings for a request: base settings + request-scoped
    /// token/project_id overrides for `@secured` tools.
    fn effective_settings(&self, auth: &RequestAuth, secured: bool) -> Settings {
        let base = self.settings_snapshot();
        if secured && self.http_mode && !self.mock {
            base.with_request_overrides(auth.token.clone(), auth.project_id.clone(), false)
        } else if secured && self.http_mode && self.mock {
            base.with_request_overrides(None, auth.project_id.clone(), false)
        } else {
            base
        }
    }
}

impl DremioMcpServer {
    fn static_tool_list(&self, settings: &Settings) -> Vec<Tool> {
        let dremio = settings.dremio.as_ref();
        let allow_dml = dremio.map(|d| d.allow_dml()).unwrap_or(false);
        tools::enabled_tools(self.mode, settings)
            .into_iter()
            .map(|spec| {
                let is_sql = spec.kind == tools::ToolKind::RunSqlQuery;
                let mut tool = Tool::new(
                    spec.name,
                    spec.description(),
                    spec.input_schema().as_object().cloned().unwrap_or_default(),
                );
                tool.annotations = Some(ToolAnnotations::from_raw(
                    None,
                    Some(!(is_sql && allow_dml)),
                    Some(is_sql && allow_dml),
                    None,
                    None,
                ));
                tool
            })
            .collect()
    }
}

impl ServerHandler for DremioMcpServer {
    fn get_info(&self) -> ServerConfig {
        // Mirrors the Python FastMCP server's initialize result: same serverInfo
        // name ("Dremio") and capability flags (no `instructions` field).
        let mut capabilities = ServerCapabilities::builder()
            .enable_tools()
            .enable_resources()
            .enable_prompts()
            .build();
        capabilities.experimental = Some(Default::default());
        let mut prompts = PromptsCapability::default();
        prompts.list_changed = Some(false);
        capabilities.prompts = Some(prompts);
        let mut resources = ResourcesCapability::default();
        resources.subscribe = Some(false);
        resources.list_changed = Some(false);
        capabilities.resources = Some(resources);
        let mut tools = ToolsCapability::default();
        tools.list_changed = Some(false);
        capabilities.tools = Some(tools);
        let mut info = ServerConfig::new(capabilities);
        info.server_info = Implementation::new("Dremio", env!("CARGO_PKG_VERSION"));
        info
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        let auth = Self::request_auth(&context);
        // Static tools come from the configured settings (Python registers them
        // at init time), not from per-request project_id overrides.
        let settings = self.settings_snapshot();
        let mut static_tools = self.static_tool_list(&settings);

        // Refresh dynamic descriptions (SearchTableAndViews embeds live
        // semantic-layer tool descriptions when enabled).
        if self.http_mode && !self.mock {
            for tool in static_tools.iter_mut() {
                if tool.name == "SearchTableAndViews" {
                    let desc = tools::search_tables_dynamic_description(&settings).await;
                    tool.description = Some(Cow::Owned(desc));
                }
            }
        }

        // Remote AI tool registry merging exists only in the streamable-HTTP
        // server class (`FastMCPServerWithAuthToken`) of the Python original;
        // stdio serves the static tool list only.
        let expose_remote = self.http_mode
            && settings
                .dremio
                .as_ref()
                .map(|d| d.enable_remote_tools())
                .unwrap_or(true);
        if !expose_remote {
            return Ok(ListToolsResult {
                tools: static_tools,
                ..Default::default()
            });
        }
        let scoped_settings = settings.with_request_overrides(
            if self.http_mode && !self.mock { auth.token.clone() } else { None },
            if self.http_mode { auth.project_id.clone() } else { None },
            false,
        );
        let response = ai_tools::list_tools(&scoped_settings).await;
        if let Some(error) = response.error {
            tracing::warn!("remote tool listing failed: {error}");
            return Ok(ListToolsResult {
                tools: static_tools,
                ..Default::default()
            });
        }
        let remote_names: Vec<String> = response.tools.iter().map(|t| t.name.clone()).collect();
        let replaced = tools::mcp_tools_replaced_by_remote(&remote_names);
        static_tools.retain(|t| !replaced.contains(&t.name.to_string()));
        let mut tools_out = static_tools;
        for rt in response.tools {
            let schema = rt
                .input_schema
                .as_object()
                .cloned()
                .unwrap_or_else(|| {
                    let mut m = serde_json::Map::new();
                    m.insert("type".into(), serde_json::json!("object"));
                    m
                });
            let mut tool = Tool::new(
                rt.name.clone(),
                rt.description.clone().unwrap_or_default(),
                schema,
            );
            tool.description = rt.description.map(Cow::Owned);
            tools_out.push(tool);
        }
        Ok(ListToolsResult {
            tools: tools_out,
            ..Default::default()
        })
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let name = request.name.to_string();
        let args = request.arguments.unwrap_or_default();
        let auth = Self::request_auth(&context);

        let base_settings = self.settings_snapshot();
        let static_spec = TOOL_SPECS
            .iter()
            .find(|s| s.name == name && !s.is_resource)
            .filter(|spec| tools::is_tool_for(spec, self.mode, &base_settings));

        let scope_ids = (
            auth.project_id
                .clone()
                .or_else(|| base_settings.dremio.as_ref().and_then(|d| d.project_id())),
            auth.org_id.clone(),
        );

        if let Some(spec) = static_spec {
            let settings = self.effective_settings(&auth, spec.secured);
            if let Some(pid) = auth.project_id.clone() {
                feature_flags::set_project_id(Some(pid));
            }
            let outcome = feature_flags::LD_CONTEXT_IDS
                .scope(scope_ids, async {
                    if self.mock {
                        let payload = serde_json::json!({
                            "mock": true,
                            "tool": name,
                            "result": []
                        });
                        ToolOutcome::success_text(tools::pretty(&payload))
                    } else {
                        tracing::info!(tool = %name, "Tool invocation started");
                        let outcome =
                            tools::call_tool_with_metrics(&settings, &name, &args).await;
                        tracing::info!(
                            tool = %name,
                            outcome = if outcome.is_error { "error" } else { "success" },
                            "Tool invocation completed"
                        );
                        outcome
                    }
                })
                .await;
            return Ok(outcome_to_call_tool_response(outcome));
        }

        // Dynamic remote tools: proxy unknown tool names to Dremio's AI tool
        // registry when remote tools are enabled (streamable HTTP only).
        let expose_remote = self.http_mode
            && base_settings
                .dremio
                .as_ref()
                .map(|d| d.enable_remote_tools())
                .unwrap_or(true);
        if !expose_remote {
            return Err(McpError::invalid_params(
                format!("Tool '{name}' not found (remote tools not enabled)"),
                None,
            ));
        }
        let settings = base_settings.with_request_overrides(
            if self.http_mode && !self.mock { auth.token.clone() } else { None },
            if self.http_mode { auth.project_id.clone() } else { None },
            false,
        );
        let result = ai_tools::invoke_tool(&settings, &name, serde_json::Value::Object(args)).await;
        if let Some(error) = result.error {
            return Ok(CallToolResponse::from(CallToolResult::error(vec![
                ContentBlock::text(error),
            ])));
        }
        let mut obj = serde_json::Map::new();
        if let Some(r) = result.result {
            obj.insert(
                "result".into(),
                crate::tools::normalize_result_exclude_none(&r),
            );
        }
        let value = serde_json::Value::Object(obj);
        // Python's FastMCP wraps a dict returned from a remotely-proxied tool
        // as structuredContent={"result": <dict>}.
        let mut outcome = ToolOutcome::success_text(tools::pretty(&value));
        outcome.structured = Some(value);
        Ok(outcome_to_call_tool_response(outcome))
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, McpError> {
        let settings = self.settings_snapshot();
        let resources: Vec<Resource> = tools::enabled_resources(self.mode, &settings)
            .into_iter()
            .map(|spec| {
                let mut r = Resource::new("dremio://hints", spec.name);
                r.description = Some(spec.description().to_string());
                r.mime_type = Some("application/json".to_string());
                r
            })
            .collect();
        Ok(ListResourcesResult {
            resources,
            ..Default::default()
        })
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, McpError> {
        if request.uri == "dremio://hints" {
            let contents = ResourceContents::text(tools::hints_text(), request.uri.clone())
                .with_mime_type("application/json");
            return Ok(ReadResourceResponse::Complete(ReadResourceResult::new(vec![contents])));
        }
        Err(McpError::invalid_params(
            format!("Resource not found: {}", request.uri),
            None,
        ))
    }

    async fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, McpError> {
        let mut prompt = Prompt::new(
            "System Prompt",
            Some("System-level instructions for Dremio analysis tasks"),
            Some(Vec::new()),
        );
        prompt.title = Some("System Prompt".to_string());
        Ok(ListPromptsResult {
            prompts: vec![prompt],
            ..Default::default()
        })
    }

    async fn get_prompt(
        &self,
        request: GetPromptRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<GetPromptResponse, McpError> {
        if request.name != "System Prompt" {
            return Err(McpError::invalid_params(
                format!("Unknown prompt: {}", request.name),
                None,
            ));
        }
        let settings = self.settings_snapshot();
        let text = tools::system_prompt(self.mode, &settings);
        let result = GetPromptResult::new(vec![PromptMessage::new_text(Role::User, text)])
            .with_description("System-level instructions for Dremio analysis tasks");
        Ok(GetPromptResponse::Complete(result))
    }
}

fn outcome_to_call_tool_response(outcome: ToolOutcome) -> CallToolResponse {
    let blocks: Vec<ContentBlock> = match outcome.blocks {
        Some(list) => list.into_iter().map(ContentBlock::text).collect(),
        None => vec![ContentBlock::text(outcome.text)],
    };
    let mut result = CallToolResult::success(blocks);
    result.is_error = Some(outcome.is_error);
    result.structured_content = outcome.structured;
    CallToolResponse::from(result)
}

/// Convenience helper used by tests and the `tools invoke` CLI command.
pub async fn invoke_tool_direct(settings: &Settings, name: &str, args: serde_json::Map<String, serde_json::Value>) -> ToolOutcome {
    tools::call_tool(settings, name, &args).await
}

/// Run the MCP server over stdio.
pub async fn run_stdio(server: DremioMcpServer) -> anyhow::Result<()> {
    use rmcp::ServiceExt;
    let service = server
        .serve(rmcp::transport::stdio())
        .await
        .map_err(|e| anyhow::anyhow!("MCP server failed to start: {e}"))?;
    service.waiting().await?;
    Ok(())
}
