// Ported from dremio/dremio-mcp (https://github.com/dremio/dremio-mcp),
// Copyright 2025 Dremio Corporation, licensed under the Apache License, Version 2.0.
// Modified and re-implemented in Rust; see LICENSE and NOTICE.

use anyhow::Result;
use clap::{Args, Parser, Subcommand, ValueEnum};
use dremio_mcp_rust::api::oauth2;
use dremio_mcp_rust::logging;
use dremio_mcp_rust::server::http::serve_http;
use dremio_mcp_rust::server::mock_auth::MockJwtIssuer;
use dremio_mcp_rust::server::{run_stdio, DremioMcpServer};
use dremio_mcp_rust::settings::{
    self, default_config_path, load_settings, write_settings, ApiSettings, Dremio, HttpRetry,
    OAuth2, Settings, ToolsConfig,
};
use dremio_mcp_rust::tool_type::ToolType;
use dremio_mcp_rust::tools;
use serde_json::json;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;

#[derive(Parser)]
#[command(name = "dremio-mcp-server", about = "Dremio MCP server (Rust port)", version)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Run the DremioAI MCP server
    Run(RunArgs),
    /// Configuration management
    Config {
        #[command(subcommand)]
        command: ConfigCommands,
    },
    /// Support for testing tools directly
    Tools {
        #[command(subcommand)]
        command: ToolsCommands,
    },
}

#[derive(Args, Debug)]
struct RunArgs {
    /// The config yaml for various options
    #[arg(short = 'c', long = "cfg", alias = "config-file", value_name = "CONFIG_FILE")]
    config_file: Option<PathBuf>,
    /// Log to file
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true")]
    log_to_file: bool,
    /// Enable JSON logs
    #[arg(long, default_value_t = false, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true")]
    enable_json_logging: bool,
    /// Run MCP as streaming HTTP
    #[arg(long, default_value_t = false, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true")]
    enable_streaming_http: bool,
    /// The log level
    #[arg(long, default_value = "INFO")]
    log_level: String,
    /// The port to listen on
    #[arg(long)]
    port: Option<u16>,
    /// Where the server listens for requests
    #[arg(long, default_value = "127.0.0.1")]
    host: String,
    /// Run in mock mode for client sanity testing
    #[arg(long, default_value_t = false, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true")]
    mock: bool,
    /// Mock mode: access token expiry in seconds
    #[arg(long, default_value_t = 3600)]
    mock_token_expiry: u64,
    /// Mock mode: refresh token expiry in seconds
    #[arg(long, default_value_t = 86400)]
    mock_refresh_token_expiry: u64,
    /// Disable DNS rebinding protection for the streamable-HTTP transport
    #[arg(long, default_value_t = false, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true")]
    disable_dns_rebinding_protection: bool,
}

#[derive(Subcommand)]
enum ConfigCommands {
    /// Show default configuration, if it exists
    List {
        /// Show the filename for default config file
        #[arg(long, default_value_t = false)]
        show_filename: bool,
        /// The type of configuration to show
        #[arg(long = "type", value_enum, default_value_t = ConfigType::Dremioai)]
        config_type: ConfigType,
    },
    /// Create DremioAI or LLM configuration files
    Create {
        #[command(subcommand)]
        command: CreateCommands,
    },
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum ConfigType {
    Dremioai,
    Claude,
}

#[derive(Subcommand)]
enum CreateCommands {
    /// Create a default configuration file
    Dremioai {
        /// The Dremio URL or shorthand for Dremio Cloud regions (prod, prodemea)
        #[arg(long)]
        uri: String,
        /// The Dremio PAT. If it starts with @ the rest is treated as a filename
        #[arg(long)]
        pat: String,
        /// The Dremio project id, only if connecting to Dremio Cloud
        #[arg(long)]
        project_id: Option<String>,
        /// MCP server mode
        #[arg(short = 'm', long = "mode", value_enum)]
        mode: Vec<ModeArg>,
        /// Enable semantic search
        #[arg(long, default_value_t = false)]
        enable_search: bool,
        /// The ID of OAuth application, for OAuth2 logon support
        #[arg(long)]
        oauth_client_id: Option<String>,
        /// Dry run, do not overwrite the config file. Just print it
        #[arg(long, default_value_t = false)]
        dry_run: bool,
    },
    /// Create a default configuration file for Claude
    Claude {
        /// Dry run, do not overwrite the config file. Just print it
        #[arg(long, default_value_t = false)]
        dry_run: bool,
    },
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum ModeArg {
    #[value(name = "FOR_SELF")]
    ForSelf,
    #[value(name = "FOR_PROMETHEUS")]
    ForPrometheus,
    #[value(name = "FOR_DATA_PATTERNS")]
    ForDataPatterns,
    #[value(name = "EXPERIMENTAL")]
    Experimental,
    #[value(name = "DYNAMIC_REMOTE_TOOLS")]
    DynamicRemoteTools,
}

impl ModeArg {
    fn tool_type(self) -> ToolType {
        match self {
            ModeArg::ForSelf => ToolType::FOR_SELF,
            ModeArg::ForPrometheus => ToolType::FOR_PROMETHEUS,
            ModeArg::ForDataPatterns => ToolType::FOR_DATA_PATTERNS,
            ModeArg::Experimental => ToolType::EXPERIMENTAL,
            ModeArg::DynamicRemoteTools => ToolType::DYNAMIC_REMOTE_TOOLS,
        }
    }
}

#[derive(Subcommand)]
enum ToolsCommands {
    /// List the available tools
    List {
        /// MCP server mode
        #[arg(short = 'm', long = "mode", value_enum)]
        mode: Vec<ModeArg>,
    },
    /// Execute an available tool
    Invoke {
        /// The tool to execute
        #[arg(short = 't', long = "tool")]
        tool: String,
        /// The config yaml for various options
        #[arg(short = 'c', long = "cfg", alias = "config-file")]
        config_file: Option<PathBuf>,
        /// The arguments to pass to the tool (arg=value ...)
        #[arg(value_name = "ARGS")]
        args: Vec<String>,
    },
}

fn get_claude_config_path() -> PathBuf {
    if cfg!(target_os = "windows") {
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("AppData")
            .join("Roaming")
            .join("Claude")
            .join("claude_desktop_config.json")
    } else if cfg!(target_os = "macos") {
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("Library")
            .join("Application Support")
            .join("Claude")
            .join("claude_desktop_config.json")
    } else {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                dirs::home_dir()
                    .unwrap_or_else(|| PathBuf::from("."))
                    .join(".config")
            })
            .join("Claude")
            .join("claude_desktop_config.json")
    }
}

fn create_claude_config(dry_run: bool) -> Result<()> {
    let path = get_claude_config_path();
    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| "dremio-mcp-server".to_string());
    let entry = json!({"command": exe, "args": ["run"]});
    let mut config: serde_json::Value = if path.exists() {
        serde_json::from_str(&std::fs::read_to_string(&path)?)?
    } else {
        json!({"mcpServers": {}})
    };
    if !config.get("mcpServers").map(|v| v.is_object()).unwrap_or(false) {
        config["mcpServers"] = json!({});
    }
    config["mcpServers"]["Dremio"] = entry;
    if dry_run {
        println!("{}", serde_json::to_string_pretty(&config)?);
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    // Python's json.dump uses compact separators by default; pretty output is
    // compatible JSON either way.
    std::fs::write(&path, serde_json::to_string(&config)?)?;
    println!("Created default config file: {}", path.display());
    Ok(())
}

fn config_mode_string(modes: &[ModeArg], default: ToolType) -> String {
    if modes.is_empty() {
        default.as_config_string()
    } else {
        modes
            .iter()
            .fold(ToolType::NONE, |acc, m| acc.union(m.tool_type()))
            .as_config_string()
    }
}

fn mode_from_modes(modes: &[ModeArg], default: ToolType) -> ToolType {
    if modes.is_empty() {
        default
    } else {
        modes
            .iter()
            .fold(ToolType::NONE, |acc, m| acc.union(m.tool_type()))
    }
}

fn apply_runtime_mutable(current: &mut Settings, candidate: &Settings) {
    if let (Some(cur), Some(new)) = (current.dremio.as_mut(), candidate.dremio.as_ref()) {
        if cur.enable_search != new.enable_search {
            cur.enable_search = new.enable_search;
        }
        if cur.allow_dml != new.allow_dml {
            cur.allow_dml = new.allow_dml;
        }
        if cur.max_result_bytes != new.max_result_bytes {
            cur.max_result_bytes = new.max_result_bytes;
        }
        if cur.enable_remote_tools != new.enable_remote_tools {
            cur.enable_remote_tools = new.enable_remote_tools;
        }
        if cur.enable_semantic_layer != new.enable_semantic_layer {
            cur.enable_semantic_layer = new.enable_semantic_layer;
        }
        if cur.search_top_n != new.search_top_n {
            cur.search_top_n = new.search_top_n;
        }
        if cur.implicit_pat_exchange != new.implicit_pat_exchange {
            cur.implicit_pat_exchange = new.implicit_pat_exchange;
        }
        let new_api = new.api.clone().unwrap_or(ApiSettings::default());
        let cur_api = cur.api.get_or_insert_with(ApiSettings::default);
        if cur_api.polling_interval != new_api.polling_interval {
            cur_api.polling_interval = new_api.polling_interval;
        }
        if cur_api.job_timeout_secs != new_api.job_timeout_secs {
            cur_api.job_timeout_secs = new_api.job_timeout_secs;
        }
        let new_retry = new_api.http_retry.clone().unwrap_or_else(HttpRetry::default);
        let cur_retry = cur_api.http_retry.get_or_insert_with(HttpRetry::default);
        if cur_retry.max_retries != new_retry.max_retries {
            cur_retry.max_retries = new_retry.max_retries;
        }
        if cur_retry.initial_delay != new_retry.initial_delay {
            cur_retry.initial_delay = new_retry.initial_delay;
        }
        if cur_retry.max_delay != new_retry.max_delay {
            cur_retry.max_delay = new_retry.max_delay;
        }
        if cur_retry.backoff_multiplier != new_retry.backoff_multiplier {
            cur_retry.backoff_multiplier = new_retry.backoff_multiplier;
        }
    }
    if current.log_level != candidate.log_level {
        current.log_level = candidate.log_level.clone();
    }
    if current.loggers != candidate.loggers {
        current.loggers = candidate.loggers.clone();
    }
}

async fn settings_refresh_loop(
    shared: Arc<RwLock<Settings>>,
    path: Option<PathBuf>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    let mut interval = tokio::time::interval(Duration::from_secs(60));
    interval.tick().await; // first tick completes immediately
    loop {
        tokio::select! {
            _ = interval.tick() => {},
            _ = shutdown.changed() => break,
        }
        let Some(path) = path.as_ref() else { continue };
        let candidate = match load_settings(Some(path)) {
            Ok((c, _)) => c,
            Err(e) => {
                tracing::warn!("Skipping config reload for {}: {e}", path.display());
                continue;
            }
        };
        {
            let mut guard = shared.write().unwrap_or_else(|e| e.into_inner());
            apply_runtime_mutable(&mut guard, &candidate);
            settings::set_base_settings(guard.clone());
        }
        tracing::info!("Checked runtime-mutable settings from {}", path.display());
    }
}

async fn run_command(args: RunArgs) -> Result<()> {
    logging::setup(args.enable_json_logging, args.log_to_file, &args.log_level);

    let mut mock_issuer: Option<Arc<MockJwtIssuer>> = None;
    let transport_http;
    let mut config_path: Option<PathBuf> = None;
    let settings_snapshot: Settings;

    if args.mock {
        transport_http = true;
        let mut s = Settings::default();
        s.dremio = Some(Dremio {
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
        settings::set_base_settings(s.clone());
        settings_snapshot = s;
    } else {
        transport_http = args.enable_streaming_http;
        let s = settings::configure(args.config_file.as_deref())?;
        config_path = Some(
            args.config_file
                .clone()
                .unwrap_or_else(default_config_path),
        );
        if let Some(loggers) = s.loggers.as_ref().filter(|l| !l.is_empty()) {
            tracing::info!(
                "Scoped log level {} for loggers {}",
                s.log_level.clone().unwrap_or_default(),
                loggers.join(", ")
            );
        }
        if let Some(dremio) = s.dremio.as_ref() {
            if dremio.oauth_supported() && dremio.oauth_configured() {
                let oauth = dremio.oauth2.as_ref().expect("configured");
                if oauth.has_expired() || dremio.pat.is_none() {
                    match oauth2::ensure_access_token(&s).await {
                        Ok(_) => {
                            tracing::info!("OAuth2 token refreshed");
                        }
                        Err(e) => tracing::warn!("OAuth2 token refresh failed: {e}"),
                    }
                    let refreshed = settings::configure(args.config_file.as_deref())?;
                    settings_snapshot = refreshed;
                } else {
                    settings_snapshot = s;
                }
            } else {
                settings_snapshot = s;
            }
        } else {
            settings_snapshot = s;
        }
    }

    let mode = settings_snapshot.tools.server_mode;
    let effective_port = args.port.unwrap_or(8000);
    if args.mock {
        let issuer_url = format!("http://{}:{}", args.host, args.port.unwrap_or(8000));
        mock_issuer = Some(Arc::new(MockJwtIssuer::new(
            issuer_url,
            args.mock_token_expiry,
            args.mock_refresh_token_expiry,
        )));
    }

    let shared = Arc::new(RwLock::new(settings_snapshot.clone()));
    let server = DremioMcpServer::new(
        mode,
        shared.clone(),
        args.mock,
        mock_issuer,
        transport_http,
    );

    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);

    // Optional Prometheus metrics server on a separate port.
    if !args.mock {
        if let Some(dremio) = settings_snapshot.dremio.as_ref() {
            if dremio.prometheus_metrics_enabled() {
                if let Some(metrics_port) = dremio.prometheus_metrics_port() {
                    let host = args.host.clone();
                    let rx = shutdown_rx.clone();
                    tokio::spawn(async move {
                        dremio_mcp_rust::metrics::serve_metrics(host, metrics_port, rx).await;
                    });
                }
            }
        }
    }

    // Periodic config reload (runtime-mutable fields only).
    {
        let rx = shutdown_rx.clone();
        let shared = shared.clone();
        tokio::spawn(settings_refresh_loop(shared, config_path, rx));
    }

    if transport_http {
        // Ctrl-C triggers graceful shutdown via the watch channel.
        let tx = shutdown_tx.clone();
        tokio::spawn(async move {
            let _ = tokio::signal::ctrl_c().await;
            let _ = tx.send(true);
        });
        let result = serve_http(
            server,
            args.host.clone(),
            effective_port,
            args.disable_dns_rebinding_protection,
            shutdown_rx,
        )
        .await;
        let _ = shutdown_tx.send(true);
        result
    } else {
        let result = run_stdio(server).await;
        let _ = shutdown_tx.send(true);
        result
    }
}

fn config_command(cmd: ConfigCommands) -> Result<()> {
    match cmd {
        ConfigCommands::List {
            show_filename,
            config_type,
        } => match config_type {
            ConfigType::Dremioai => {
                let dc = default_config_path();
                println!("Default config file: {} (exists = {})", dc.display(), dc.exists());
                if !show_filename {
                    settings::configure(Some(&dc))?;
                    if let Some(rendered) = write_settings(Some(&dc), &settings::instance(), true)? {
                        println!("{rendered}");
                    }
                }
                println!("Default log file: {}", logging::log_file_path().display());
            }
            ConfigType::Claude => {
                let cc = get_claude_config_path();
                println!("Default config file: '{}' (exists = {})", cc.display(), cc.exists());
                if !show_filename && cc.exists() {
                    let content: serde_json::Value =
                        serde_json::from_str(&std::fs::read_to_string(&cc)?)?;
                    println!("{}", serde_json::to_string_pretty(&content)?);
                }
            }
        },
        ConfigCommands::Create { command } => match command {
            CreateCommands::Dremioai {
                uri,
                pat,
                project_id,
                mode,
                enable_search,
                oauth_client_id,
                dry_run,
            } => {
                let resolved_uri = Dremio::resolve_uri(&uri)?;
                let mode_string = config_mode_string(&mode, ToolType::FOR_DATA_PATTERNS);
                let dremio = Dremio {
                    uri: resolved_uri,
                    pat: Some(pat),
                    project_id,
                    enable_search: Some(enable_search),
                    oauth2: oauth_client_id.map(|client_id| OAuth2 {
                        client_id,
                        refresh_token: None,
                        dremio_user_identifier: None,
                        expiry: None,
                    }),
                    allow_dml: Some(false),
                    extract_org_id_from_jwt: Some(false),
                    auth_issuer_uri_override: None,
                    auth_resource_uri_override: None,
                    jwks_uri: None,
                    implicit_pat_exchange: Some(true),
                    jwks_cache_lifespan: Some(3600),
                    jwks_token_expiry_buffer_secs: 60,
                    wlm: None,
                    max_result_bytes: Some(204_800),
                    api: Some(ApiSettings::default()),
                    metrics: None,
                    enable_remote_tools: Some(true),
                    enable_semantic_layer: Some(false),
                    search_top_n: Some(10),
                };
                let s = Settings {
                    log_level: Some("INFO".to_string()),
                    loggers: None,
                    dremio: Some(dremio),
                    tools: ToolsConfig {
                        server_mode: ToolType::parse_mode(&mode_string)
                            .map_err(|e| anyhow::anyhow!(e))?,
                    },
                    launchdarkly: None,
                    prometheus: None,
                };
                let path = default_config_path();
                if let Some(rendered) = write_settings(Some(&path), &s, dry_run)? {
                    println!("{rendered}");
                } else {
                    println!("Created default config file: {}", path.display());
                }
            }
            CreateCommands::Claude { dry_run } => create_claude_config(dry_run)?,
        },
    }
    Ok(())
}

async fn tools_command(cmd: ToolsCommands) -> Result<()> {
    match cmd {
        ToolsCommands::List { mode } => {
            let mode = mode_from_modes(&mode, ToolType::FOR_SELF);
            let settings = settings::instance();
            println!("Tools list");
            for spec in tools::enabled_tools(mode, &settings) {
                let description_first_lines: String = spec
                    .description()
                    .lines()
                    .next()
                    .unwrap_or("No Description")
                    .to_string();
                println!(
                    "{}\t{}\t{}",
                    spec.name,
                    description_first_lines,
                    spec.for_types.as_config_string().replace(',', "|")
                );
            }
        }
        ToolsCommands::Invoke {
            tool,
            config_file,
            args,
        } => {
            let settings = settings::configure(config_file.as_deref())?;
            let mut map = serde_json::Map::new();
            for arg in args {
                let Some((k, v)) = arg.split_once('=') else {
                    anyhow::bail!("Argument {arg} is not in the form arg=value");
                };
                map.insert(k.to_string(), parse_arg_value(v));
            }
            let all_tools: Vec<&'static tools::ToolSpec> = tools::TOOL_SPECS
                .iter()
                .filter(|s| !s.is_resource)
                .collect();
            if !all_tools.iter().any(|t| t.name == tool) {
                anyhow::bail!("Tool {tool} not found");
            }
            let outcome = tools::call_tool_with_metrics(&settings, &tool, &map).await;
            println!("{}", outcome.text);
            if outcome.is_error {
                std::process::exit(1);
            }
        }
    }
    Ok(())
}

/// Interpret a CLI `arg=value` the way Python would receive it as a string,
/// except obvious JSON values (lists, objects, booleans, numbers) are parsed.
fn parse_arg_value(v: &str) -> serde_json::Value {
    if v.starts_with('[') || v.starts_with('{') {
        if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(v) {
            return parsed;
        }
    }
    serde_json::Value::String(v.to_string())
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Commands::Run(args) => run_command(args).await,
        Commands::Config { command } => config_command(command),
        Commands::Tools { command } => tools_command(command).await,
    }
}

