// Ported from dremio/dremio-mcp (https://github.com/dremio/dremio-mcp),
// Copyright 2025 Dremio Corporation, licensed under the Apache License, Version 2.0.
// Modified and re-implemented in Rust; see LICENSE and NOTICE.

use crate::api::dremio::ai_tools::{self, InvokeToolResponse};
use crate::api::dremio::catalog::{self, PathOrId};
use crate::api::dremio::search::{self, Category};
use crate::api::dremio::sql;
use crate::api::dremio::usage;
use crate::api::prometheus as vm;
use crate::api::transport::ApiError;
use crate::metrics::metrics;
use crate::settings::Settings;
use crate::tool_docs::*;
use crate::tool_type::ToolType;
use serde_json::{json, Map, Value};
use sqlparser::ast::Statement;
use sqlparser::dialect::GenericDialect;
use sqlparser::parser::Parser;
use std::time::Instant;

#[derive(Debug, Clone)]
pub struct ToolOutcome {
    pub text: String,
    pub blocks: Option<Vec<String>>,
    pub is_error: bool,
    pub structured: Option<Value>,
}

impl ToolOutcome {
    pub fn success_text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            blocks: None,
            is_error: false,
            structured: None,
        }
    }
    pub fn success_json(value: &Value) -> Self {
        Self::success_text(pretty(value))
    }
    /// FastMCP's `_convert_to_content` turns a Python list result into one text
    /// block per item.
    pub fn success_list_blocks(items: Vec<Value>) -> Self {
        let blocks: Vec<String> = items.iter().map(pretty).collect();
        Self {
            text: blocks.first().cloned().unwrap_or_default(),
            blocks: Some(blocks),
            is_error: false,
            structured: None,
        }
    }
    /// `_call_tool_result(payload, is_error, include_structured, text)`.
    pub fn from_payload(payload: Value, is_error: bool, include_structured: bool, text: Option<String>) -> Self {
        let text = text.unwrap_or_else(|| pretty(&payload));
        let structured = if include_structured {
            Some(json!({"result": payload}))
        } else {
            None
        };
        Self {
            text,
            blocks: None,
            is_error,
            structured,
        }
    }
    pub fn error_text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            blocks: None,
            is_error: true,
            structured: None,
        }
    }
    /// Mirrors FastMCP's wrapper for exceptions raised inside a tool:
    /// `"Error executing tool {name}: {error}"`.
    pub fn tool_error(tool: &str, err: impl std::fmt::Display) -> Self {
        Self::error_text(format!("Error executing tool {tool}: {err}"))
    }
}

pub fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| "null".to_string())
}

pub fn compact(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "null".to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ToolKind {
    RunSqlQuery,
    BuildUsageReport,
    Hints,
    GetUsefulSystemTableNames,
    GetSchemaOfTable,
    GetTableOrViewLineage,
    SearchTableAndViews,
    SearchMetrics,
    GetTableRelationships,
    DiscoverDynamicTools,
    CallDynamicTool,
    GetRelevantMetrics,
    GetMetricSchema,
    RunPromQL,
    GetDescriptionOfTableOrSchema,
    // Resources are not tools but share the mode filtering logic in Python.
    ResourceHintsMarker,
}

#[derive(Debug, Clone, Copy)]
pub struct ToolSpec {
    pub kind: ToolKind,
    pub name: &'static str,
    pub for_types: ToolType,
    pub project_id_required: bool,
    pub dynamic_description: bool,
    pub secured: bool,
    pub is_resource: bool,
}

const fn tt(bits: u8) -> ToolType {
    ToolType(bits)
}

/// Python `ToolType` bits: FOR_SELF=1, FOR_PROMETHEUS=2, FOR_DATA_PATTERNS=4,
/// EXPERIMENTAL=8, DYNAMIC_REMOTE_TOOLS=16.
pub static TOOL_SPECS: &[ToolSpec] = &[
    ToolSpec { kind: ToolKind::RunSqlQuery, name: "RunSqlQuery", for_types: tt(1 | 4), project_id_required: false, dynamic_description: false, secured: true, is_resource: false },
    ToolSpec { kind: ToolKind::BuildUsageReport, name: "BuildUsageReport", for_types: tt(1), project_id_required: true, dynamic_description: false, secured: true, is_resource: false },
    ToolSpec { kind: ToolKind::GetUsefulSystemTableNames, name: "GetUsefulSystemTableNames", for_types: tt(1 | 4), project_id_required: false, dynamic_description: false, secured: false, is_resource: false },
    ToolSpec { kind: ToolKind::GetSchemaOfTable, name: "GetSchemaOfTable", for_types: tt(1 | 4), project_id_required: false, dynamic_description: false, secured: true, is_resource: false },
    ToolSpec { kind: ToolKind::GetTableOrViewLineage, name: "GetTableOrViewLineage", for_types: tt(1 | 4), project_id_required: false, dynamic_description: false, secured: true, is_resource: false },
    ToolSpec { kind: ToolKind::SearchTableAndViews, name: "SearchTableAndViews", for_types: tt(1 | 4 | 8), project_id_required: false, dynamic_description: true, secured: true, is_resource: false },
    ToolSpec { kind: ToolKind::SearchMetrics, name: "SearchMetrics", for_types: tt(16), project_id_required: false, dynamic_description: false, secured: true, is_resource: false },
    ToolSpec { kind: ToolKind::GetTableRelationships, name: "GetTableRelationships", for_types: tt(16), project_id_required: false, dynamic_description: false, secured: true, is_resource: false },
    ToolSpec { kind: ToolKind::DiscoverDynamicTools, name: "DiscoverDynamicTools", for_types: tt(16), project_id_required: false, dynamic_description: false, secured: true, is_resource: false },
    ToolSpec { kind: ToolKind::CallDynamicTool, name: "CallDynamicTool", for_types: tt(16), project_id_required: false, dynamic_description: false, secured: true, is_resource: false },
    ToolSpec { kind: ToolKind::GetRelevantMetrics, name: "GetRelevantMetrics", for_types: tt(2), project_id_required: false, dynamic_description: false, secured: false, is_resource: false },
    ToolSpec { kind: ToolKind::GetMetricSchema, name: "GetMetricSchema", for_types: tt(2), project_id_required: false, dynamic_description: false, secured: false, is_resource: false },
    ToolSpec { kind: ToolKind::RunPromQL, name: "RunPromQL", for_types: tt(2), project_id_required: false, dynamic_description: false, secured: false, is_resource: false },
    ToolSpec { kind: ToolKind::GetDescriptionOfTableOrSchema, name: "GetDescriptionOfTableOrSchema", for_types: tt(1 | 4), project_id_required: false, dynamic_description: false, secured: true, is_resource: false },
    ToolSpec { kind: ToolKind::Hints, name: "Hints", for_types: tt(1), project_id_required: false, dynamic_description: false, secured: false, is_resource: true },
];

impl ToolSpec {
    pub fn description(&self) -> &'static str {
        match self.kind {
            ToolKind::RunSqlQuery => DOC_RUNSQLQUERY,
            ToolKind::BuildUsageReport => DOC_BUILDUSAGEREPORT,
            ToolKind::Hints | ToolKind::ResourceHintsMarker => DOC_HINTS,
            ToolKind::GetUsefulSystemTableNames => DOC_GETUSEFULSYSTEMTABLENAMES,
            ToolKind::GetSchemaOfTable => DOC_GETSCHEMAOFTABLE,
            ToolKind::GetTableOrViewLineage => DOC_GETTABLEORVIEWLINEAGE,
            ToolKind::SearchTableAndViews => DOC_SEARCHTABLEANDVIEWS,
            ToolKind::SearchMetrics => DOC_SEARCHMETRICS,
            ToolKind::GetTableRelationships => DOC_GETTABLERELATIONSHIPS,
            ToolKind::DiscoverDynamicTools => DOC_DISCOVERDYNAMICTOOLS,
            ToolKind::CallDynamicTool => DOC_CALLDYNAMICTOOL,
            ToolKind::GetRelevantMetrics => DOC_GETRELEVANTMETRICS,
            ToolKind::GetMetricSchema => DOC_GETMETRICSCHEMA,
            ToolKind::RunPromQL => DOC_RUNPROMQL,
            ToolKind::GetDescriptionOfTableOrSchema => DOC_GETDESCRIPTIONOFTABLEORSCHEMA,
        }
    }

    /// Input schemas match the pydantic-generated schemas of the Python original
    /// (titles, property order, required lists) so MCP clients see the same contract.
    pub fn input_schema(&self) -> Value {
        match self.kind {
            ToolKind::RunSqlQuery => json!({
                "properties": {"query": {"title": "Query", "type": "string"}},
                "required": ["query"], "title": "invokeArguments", "type": "object"
            }),
            ToolKind::BuildUsageReport => json!({
                "properties": {"by": {"anyOf": [{"enum": ["PROJECT", "ENGINE"], "type": "string"}, {"type": "null"}], "default": "ENGINE", "title": "By"}},
                "title": "invokeArguments", "type": "object"
            }),
            ToolKind::GetUsefulSystemTableNames
            | ToolKind::DiscoverDynamicTools
            | ToolKind::GetRelevantMetrics => json!({
                "properties": {}, "title": "invokeArguments", "type": "object"
            }),
            ToolKind::GetSchemaOfTable | ToolKind::GetTableOrViewLineage => json!({
                "properties": {"table_name": {"anyOf": [{"type": "string"}, {"items": {"type": "string"}, "type": "array"}], "title": "Table Name"}},
                "required": ["table_name"], "title": "invokeArguments", "type": "object"
            }),
            ToolKind::SearchTableAndViews => json!({
                "properties": {
                    "query": {"title": "Query", "type": "string"},
                    "topN": {"anyOf": [{"type": "integer"}, {"type": "null"}], "default": null, "title": "Topn"}
                },
                "required": ["query"], "title": "invokeArguments", "type": "object"
            }),
            ToolKind::SearchMetrics => json!({
                "properties": {"query": {"title": "Query", "type": "string"}},
                "required": ["query"], "title": "invokeArguments", "type": "object"
            }),
            ToolKind::GetTableRelationships => json!({
                "properties": {"path": {"items": {"type": "string"}, "title": "Path", "type": "array"}},
                "required": ["path"], "title": "invokeArguments", "type": "object"
            }),
            ToolKind::CallDynamicTool => json!({
                "properties": {
                    "tool_name": {"title": "Tool Name", "type": "string"},
                    "tool_arguments": {"anyOf": [{"type": "string"}, {"additionalProperties": true, "type": "object"}], "title": "Tool Arguments"}
                },
                "required": ["tool_name", "tool_arguments"], "title": "invokeArguments", "type": "object"
            }),
            ToolKind::GetMetricSchema => json!({
                "properties": {"metric": {"title": "Metric", "type": "string"}},
                "required": ["metric"], "title": "invokeArguments", "type": "object"
            }),
            ToolKind::RunPromQL => json!({
                "properties": {"promql_query": {"title": "Promql Query", "type": "string"}},
                "required": ["promql_query"], "title": "invokeArguments", "type": "object"
            }),
            ToolKind::GetDescriptionOfTableOrSchema => json!({
                "properties": {"name": {"anyOf": [{"items": {"type": "string"}, "type": "array"}, {"type": "string"}], "title": "Name"}},
                "required": ["name"], "title": "invokeArguments", "type": "object"
            }),
            ToolKind::Hints | ToolKind::ResourceHintsMarker => json!({
                "properties": {}, "title": "invokeArguments", "type": "object"
            })
        }
    }
}

/// Python `is_tool_for(tool, tool_type, dremio)`.
pub fn is_tool_for(spec: &ToolSpec, mode: ToolType, settings: &Settings) -> bool {
    let dremio = settings.dremio.as_ref();
    if spec.project_id_required {
        if dremio.and_then(|d| d.project_id()).is_none() {
            return false;
        }
    }
    if spec.for_types.contains(ToolType::EXPERIMENTAL) {
        let enabled = dremio.map(|d| d.enable_search()).unwrap_or(false);
        if !enabled {
            return false;
        }
    }
    mode.contains(spec.for_types) || (mode.0 & spec.for_types.0) != 0
}

pub fn enabled_tools(mode: ToolType, settings: &Settings) -> Vec<&'static ToolSpec> {
    TOOL_SPECS
        .iter()
        .filter(|s| !s.is_resource && is_tool_for(s, mode, settings))
        .collect()
}

pub fn enabled_resources(mode: ToolType, settings: &Settings) -> Vec<&'static ToolSpec> {
    TOOL_SPECS
        .iter()
        .filter(|s| s.is_resource && is_tool_for(s, mode, settings))
        .collect()
}

pub fn spec_by_name(name: &str) -> Option<&'static ToolSpec> {
    TOOL_SPECS.iter().find(|s| s.name == name)
}

/// Python `tools.system_prompt()`.
///
/// Note: the Python original computes an `all_tools` summary from the enabled
/// tools but never interpolates it into the returned f-string (upstream bug),
/// so the prompt is the fixed instruction block only. Kept faithful for parity.
pub fn system_prompt(_mode: ToolType, _settings: &Settings) -> String {
    r#"
    You are helpful AI bot with access to several tools for analyzing Dremio cluster, data, tables and jobs.
    Note:
    - In general prefer to illustrate results using interactive graphical plots
    - Use UNNEST instead of FLATTEN for arrays like queriedDatasets
    - Use ARRAY_TO_STRING([array], ',') to convert arrays to strings
    - Make sure to ensure reserved words like count, etc are enclosed in double quotes. You must not quote reserved words if they are input to a function like EXTRACT.
    - Components in paths to views and tables must be double-quoted.
    - You must distinguish between user requests that intend to get a result of a SQL query or to generate SQL. The result of the former is the SQL query's result, the result of the latter is a SQL query.
    - You must use correct SQL syntax, you may use "EXPLAIN" to validate SQL or run it with LIMIT 1 to validate the syntax.
    - You must use the GetDescriptionOfTableOrSchema tool to get the descriptions of multiple tables and schemas before deciding the relevance.
    - You must consider views/tables in all search results not just top 1 or 2. The search is not perfect.
    - Consider sampling rows from multiple tables/views to understand what's in the data before deciding what table to use.
    - If the user prompt is in non English language, you must first translate it to English before attempting to search. Respond in the language of the user's prompt.
    - You must check your answer before finalizing the Result.
    - You must use various SQL select statements to calculate statistics and distribution of columns from the table;
    - You must use TO_DATE instead of DATE to convert to date type
    - To create INTERVAL use CAST(1 as INTERVAL DAY); instead of DAY, HOUR, MONTH, MIN can be used as well
    "#
    .to_string()
}

// ---------------------------------------------------------------------------
// Argument helpers
// ---------------------------------------------------------------------------

fn arg_str(args: &Map<String, Value>, key: &str) -> Option<String> {
    match args.get(key) {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Null) | None => None,
        Some(other) => Some(other.to_string()),
    }
}

fn required_str(args: &Map<String, Value>, key: &str) -> Result<String, ToolOutcome> {
    match args.get(key) {
        Some(Value::String(s)) => Ok(s.clone()),
        Some(Value::Null) | None => Err(ToolOutcome::error_text(format!(
            "missing required argument: {key}"
        ))),
        Some(other) => Ok(other.to_string()),
    }
}

fn arg_string_or_list(args: &Map<String, Value>, key: &str) -> Result<Vec<String>, ToolOutcome> {
    match args.get(key) {
        Some(Value::String(s)) => Ok(vec![s.clone()]),
        Some(Value::Array(arr)) => Ok(arr
            .iter()
            .filter_map(|v| v.as_str().map(|s| s.to_string()))
            .collect()),
        _ => Err(ToolOutcome::error_text(format!(
            "missing required argument: {key}"
        ))),
    }
}

// ---------------------------------------------------------------------------
// Tool implementations
// ---------------------------------------------------------------------------

/// DML/DDL keywords that the fallback regex checks when SQL parsing fails.
fn contains_dml_keyword(sql: &str) -> bool {
    let lower = sql.to_ascii_lowercase();
    const KEYWORDS: [&str; 8] = [
        "drop",
        "insert",
        "update",
        "truncate",
        "delete",
        "copy into",
        "alter",
        "create",
    ];
    for kw in KEYWORDS {
        let mut start = 0usize;
        while let Some(idx) = lower[start..].find(kw) {
            let before_ok = if idx == 0 {
                true
            } else {
                let prev = lower.as_bytes()[start + idx - 1];
                !(prev.is_ascii_alphanumeric() || prev == b'_')
            };
            let after_idx = start + idx + kw.len();
            let after_ok = if after_idx >= lower.len() {
                true
            } else {
                let next = lower.as_bytes()[after_idx];
                !(next.is_ascii_alphanumeric() || next == b'_')
            };
            if before_ok && after_ok {
                return true;
            }
            start += idx + 1;
        }
    }
    false
}

/// `RunSqlQuery.ensure_query_allowed(s)`.
pub fn ensure_query_allowed(settings: &Settings, sql: &str) -> Result<(), String> {
    if settings
        .dremio
        .as_ref()
        .map(|d| d.allow_dml())
        .unwrap_or(false)
    {
        return Ok(());
    }
    let dialect = GenericDialect {};
    match Parser::parse_sql(&dialect, sql) {
        Ok(stmts) => {
            let single_safe = !stmts.is_empty()
                && stmts.iter().all(|s| matches!(s, Statement::Query(_)));
            if single_safe {
                Ok(())
            } else {
                Err("The query contains a DML statement. Only select queries are allowed".to_string())
            }
        }
        Err(_) => {
            if !contains_dml_keyword(sql) {
                Ok(())
            } else {
                Err("The query contains a DML statement. Only select queries are allowed".to_string())
            }
        }
    }
}

fn format_thousands(n: i64) -> String {
    let negative = n < 0;
    let digits = n.abs().to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    if negative {
        format!("-{out}")
    } else {
        out
    }
}

fn partial_result_message(returned_rows: usize, total_rows: usize, max_bytes: i64) -> String {
    let limit = if max_bytes > 0 {
        format!("{}-byte response size limit", format_thousands(max_bytes))
    } else {
        "response size limit".to_string()
    };
    if returned_rows == 0 {
        format!(
            "The query returned {total_rows} rows, but even a single row exceeds the {limit}, so no rows are shown. Select fewer or narrower columns."
        )
    } else {
        format!(
            "Partial result: showing the first {returned_rows} of {total_rows} rows because the full result exceeds the {limit}. Do not treat these rows as complete; for answers over all rows, aggregate, filter, or select fewer columns in SQL."
        )
    }
}

fn sql_payload(records: &[Value], total_rows: usize, max_bytes: i64) -> Value {
    if records.len() >= total_rows {
        return json!({"result": records});
    }
    json!({
        "result": records,
        "truncated": true,
        "total_rows": total_rows,
        "returned_rows": records.len(),
        "truncation_reason": "byte_limit",
        "message": partial_result_message(records.len(), total_rows, max_bytes),
    })
}

fn fit_sql_payload(mut records: Vec<Value>, total_rows: usize, max_bytes: i64) -> (Value, String) {
    loop {
        let payload = sql_payload(&records, total_rows, max_bytes);
        let text = compact(&payload);
        if max_bytes <= 0 || records.is_empty() || text.len() as i64 <= max_bytes {
            return (payload, text);
        }
        records.pop();
    }
}

fn rows_within_budget(rows: &[Map<String, Value>], max_bytes: i64) -> Vec<Value> {
    let mut records = Vec::new();
    let mut used: i64 = 0;
    for row in rows {
        let record = Value::Object(row.clone());
        if max_bytes > 0 {
            used += compact(&record).len() as i64 + 1;
            if used > max_bytes {
                break;
            }
        }
        records.push(record);
    }
    records
}

async fn run_sql_query(settings: &Settings, args: &Map<String, Value>) -> ToolOutcome {
    let query = match required_str(args, "query") {
        Ok(q) => q,
        Err(e) => return e,
    };
    if let Err(_msg) = ensure_query_allowed(settings, &query) {
        return ToolOutcome::from_payload(
            json!({"error": "Only SELECT queries are allowed. DML statements are not permitted."}),
            true,
            false,
            None,
        );
    }
    let tagged_query = format!("/* dremioai: submitter=RunSqlQuery */\n{query}");
    let dremio_settings = settings.dremio.as_ref();
    let max_bytes = dremio_settings
        .map(|d| d.max_result_bytes())
        .unwrap_or(204_800);
    let project_id = dremio_settings.and_then(|d| d.project_id());
    let query_obj = sql::Query::new(tagged_query);
    match sql::run_query_result(settings, &query_obj, Some(max_bytes)).await {
        Ok(qr) => {
            let m = metrics();
            let pid = project_id.clone().unwrap_or_else(|| "None".to_string());
            m.sql_result_total_rows
                .with_label_values(&[&pid])
                .observe(qr.total_rows as f64);
            m.sql_result_pages_fetched
                .with_label_values(&[&pid])
                .observe(qr.pages_fetched as f64);
            let records = rows_within_budget(&qr.rows, max_bytes);
            let (payload, text) = fit_sql_payload(records, qr.total_rows, max_bytes);
            let returned_rows = payload
                .get("result")
                .and_then(|r| r.as_array())
                .map(|a| a.len())
                .unwrap_or(0);
            m.sql_result_returned_rows
                .with_label_values(&[&pid])
                .observe(returned_rows as f64);
            m.sql_result_response_bytes
                .with_label_values(&[&pid])
                .observe(text.len() as f64);
            if payload.get("truncated").and_then(|v| v.as_bool()).unwrap_or(false) {
                let reason = payload
                    .get("truncation_reason")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                m.sql_result_truncations
                    .with_label_values(&[&pid, reason])
                    .inc();
            }
            ToolOutcome::from_payload(payload, false, false, Some(text))
        }
        Err(ApiError::Transport(e)) => ToolOutcome::from_payload(
            json!({
                "error": e,
                "message": "The query failed. Please check the syntax and try again"
            }),
            true,
            false,
            None,
        ),
        Err(e) => ToolOutcome::tool_error("RunSqlQuery", e),
    }
}

async fn build_usage_report(settings: &Settings, args: &Map<String, Value>) -> ToolOutcome {
    let by = arg_str(args, "by").unwrap_or_else(|| "ENGINE".to_string());
    match usage::get_consolidated_usage(settings).await {
        Ok((_engines_per_project, projects_usage, engines_usage)) => {
            if by == "PROJECT" {
                let records: Vec<Value> = projects_usage.into_iter().map(Value::Object).collect();
                ToolOutcome::success_list_blocks(records)
            } else {
                let records: Vec<Value> = engines_usage.into_iter().map(Value::Object).collect();
                ToolOutcome::success_json(&json!({"results": records}))
            }
        }
        Err(e) => ToolOutcome::tool_error("BuildUsageReport", e),
    }
}

fn useful_system_table_names() -> Value {
    json!({
        "INFORMATION_SCHEMA.\"TABLES\"": "Information about tables in this cluster. Be sure to filter out SYSTEM_TABLE for looking at user tables. You must encapsulate TABLES in double quotes.",
        "sys.project.jobs_recent": "Recent job execution history including status, duration, user, and error details.",
        "sys.project.engines": "Engine configuration and status for the project.",
        "sys.organization.users": "Organization user information.",
        "INFORMATION_SCHEMA.\"COLUMNS\"": "Column-level metadata for all tables and views.",
        "INFORMATION_SCHEMA.\"VIEWS\"": "View definitions and metadata.",
    })
}

async fn get_schema_of_table(settings: &Settings, args: &Map<String, Value>) -> ToolOutcome {
    let paths: Vec<String> = match args.get("table_name") {
        Some(Value::Array(arr)) => {
            if arr.is_empty() {
                return ToolOutcome::success_json(&json!({
                    "error": "table_name must not be empty. Provide a list of path components, e.g. ['source', 'schema', 'table']."
                }));
            }
            arr.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        }
        Some(Value::String(s)) => {
            if s.trim().is_empty() {
                return ToolOutcome::success_json(&json!({
                    "error": "table_name must not be empty. Provide a dot-separated name, e.g. '\"source\".\"schema\".\"table\"'."
                }));
            }
            crate::api::dremio::split_path(s)
        }
        _ => {
            return ToolOutcome::success_json(&json!({
                "error": "table_name must not be empty. Provide a dot-separated name, e.g. '\"source\".\"schema\".\"table\"'."
            }));
        }
    };
    match catalog::get_schema(settings, &PathOrId::Path(paths), false, true, false, true).await {
        Ok(mut result) => {
            if let Some(obj) = result.as_object_mut() {
                obj.remove("sql");
            }
            ToolOutcome::success_json(&result)
        }
        Err(e) => ToolOutcome::tool_error("GetSchemaOfTable", e),
    }
}

async fn get_table_or_view_lineage(settings: &Settings, args: &Map<String, Value>) -> ToolOutcome {
    let names = match arg_string_or_list(args, "table_name") {
        Ok(n) => n,
        Err(e) => return e,
    };
    let table_name = names.first().cloned().unwrap_or_default();
    let error = json!("Unable to retrieve lineage for the specified table or view.");
    match catalog::get_lineage(settings, &table_name, true).await {
        Ok(lineage) => ToolOutcome::success_json(&lineage),
        Err(ApiError::Http { status, .. }) => {
            tracing::error!("Lineage lookup failed for {table_name}: HTTP {status}");
            let msg = match status {
                404 => "The table or view was not found. Please verify the table name and try again.",
                400 => "Lineage is not available for this table or view. Lineage is not supported for versioned datasets, and the lineage graph may be too large to return.",
                401 | 403 => "Access to the lineage of this table or view was denied. It may not exist, or you may not have permission to see it.",
                _ => "The lineage lookup failed. Please verify the table name and try again.",
            };
            ToolOutcome::success_json(&json!({"error": error, "message": msg}))
        }
        Err(ApiError::Deserialization(e)) => {
            tracing::error!("Lineage response for {table_name} could not be parsed: {e}");
            ToolOutcome::success_json(&json!({
                "error": error,
                "message": "The lineage response had an unexpected format."
            }))
        }
        Err(e) => {
            tracing::error!("Lineage lookup failed for {table_name}: {e}");
            ToolOutcome::success_json(&json!({
                "error": error,
                "message": "The lineage lookup failed. Please verify the table name and try again."
            }))
        }
    }
}

/// Dynamic description for SearchTableAndViews (semantic layer enrichment).
pub async fn search_tables_dynamic_description(settings: &Settings) -> String {
    let base = DOC_SEARCHTABLEANDVIEWS.to_string();
    if !ai_tools::is_semantic_layer_enabled(settings) {
        return base;
    }
    let descriptions = ai_tools::get_semantic_layer_tool_descriptions(settings).await;
    let mut parts = vec![
        base,
        "\nWhen semantic layer is enabled, this tool additionally enriches results:".to_string(),
    ];
    for (name, desc) in &descriptions {
        if name == "searchMetrics" {
            parts.push(format!("- **searchMetrics**: {desc}"));
        }
        if name == "getTableRelationships" {
            parts.push(format!("- **getTableRelationships**: {desc}"));
        }
    }
    parts.push(
        "\nMetric results are included with \"result_type\": \"METRIC\". TABLE/VIEW results include a \"relationships\" key when relationship data is available. The search returns at most topN results (default set by dremio.search_topN).".to_string(),
    );
    parts.join("\n")
}

async fn search_table_and_views(settings: &Settings, args: &Map<String, Value>) -> ToolOutcome {
    let query = match required_str(args, "query") {
        Ok(q) => q,
        Err(e) => return e,
    };
    let top_n = match args.get("topN") {
        Some(Value::Number(n)) => n.as_i64(),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        _ => None,
    };
    let mut max_results = settings
        .dremio
        .as_ref()
        .map(|d| d.search_top_n())
        .unwrap_or(10) as i64;
    let mut truncated = false;
    if let Some(n) = top_n {
        if n < max_results {
            max_results = n;
        } else {
            truncated = true;
        }
    }
    let max_results_usize = max_results.max(0) as usize;
    let enable_semantic = ai_tools::is_semantic_layer_enabled(settings);

    let table_fut = search::get_search_results(settings, &query, Category::Table, max_results_usize);
    let view_fut = search::get_search_results(settings, &query, Category::View, max_results_usize);
    let metric_fut = async {
        if enable_semantic {
            ai_tools::get_metrics(settings, &query).await
        } else {
            None
        }
    };
    let (table_res, view_res, metric_response) = tokio::join!(table_fut, view_fut, metric_fut);
    let table_res = match table_res {
        Ok(r) => r,
        Err(e) => return ToolOutcome::tool_error("SearchTableAndViews", e),
    };
    let view_res = match view_res {
        Ok(r) => r,
        Err(e) => return ToolOutcome::tool_error("SearchTableAndViews", e),
    };
    let mut rows: Vec<search::SearchRow> = table_res;
    rows.extend(view_res);

    let mut rel_map: std::collections::HashMap<Vec<String>, Value> = std::collections::HashMap::new();
    if enable_semantic {
        let paths: Vec<Vec<String>> = rows
            .iter()
            .filter_map(|r| r.path.clone())
            .filter(|p| !p.is_empty())
            .collect();
        let rels = ai_tools::get_relationships_for_paths(settings, &paths).await;
        for (path, resp) in rels {
            rel_map.insert(path, resp.to_snake_json());
        }
    }

    let results: Vec<Value> = rows
        .iter()
        .map(|r| {
            let mut m = r.to_json_map();
            if enable_semantic {
                let key = r.path.clone().unwrap_or_default();
                let rel = rel_map.get(&key).cloned().unwrap_or(Value::Null);
                m.insert("relationships".into(), rel);
            }
            Value::Object(m)
        })
        .collect();

    let mut results_obj = Map::new();
    results_obj.insert("tables_and_views".into(), Value::Array(results));
    if truncated {
        results_obj.insert(
            "NOTE".into(),
            Value::String(format!("Search results truncated and capped to {max_results}")),
        );
    }
    if let Some(metrics_resp) = metric_response {
        if !metrics_resp.is_empty() {
            results_obj.insert("metrics".into(), metrics_resp.to_alias_json());
        }
    }
    ToolOutcome::success_json(&json!({"results": results_obj}))
}

async fn search_metrics(settings: &Settings, args: &Map<String, Value>) -> ToolOutcome {
    let query = match required_str(args, "query") {
        Ok(q) => q,
        Err(e) => return e,
    };
    if !ai_tools::is_semantic_layer_enabled(settings) {
        return ToolOutcome::success_json(&json!({
            "error": "Semantic layer is not enabled (dremio.enable_semantic_layer)."
        }));
    }
    let result = ai_tools::invoke_tool(settings, "searchMetrics", json!({"query": query})).await;
    if let Some(err) = result.error {
        return ToolOutcome::success_json(&json!({"error": err}));
    }
    ToolOutcome::success_json(&json!({"results": result.result.map(|r| normalize_result_value(&r))}))
}

/// Serialize an `InvokeToolResponseResult` the way pydantic's `to_json` does
/// inside FastMCP's dict conversion: aliases are used and unset fields are
/// emitted as `null` (`{"errorMessage": null, ...extras}`).
pub fn normalize_result_value(result: &Value) -> Value {
    match result {
        Value::Object(map) => {
            let mut out = Map::new();
            let err = map
                .get("errorMessage")
                .or_else(|| map.get("error"))
                .cloned()
                .unwrap_or(Value::Null);
            out.insert("errorMessage".into(), err);
            for (k, v) in map {
                if k != "errorMessage" && k != "error" {
                    out.insert(k.clone(), v.clone());
                }
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

/// Serialize an `InvokeToolResponseResult` the way pydantic's
/// `model_dump(exclude_none=True)` does (field name `error`, nulls omitted).
pub fn normalize_result_exclude_none(result: &Value) -> Value {
    match result {
        Value::Object(map) => {
            let mut out = Map::new();
            if let Some(err) = map.get("errorMessage").or_else(|| map.get("error")) {
                if !err.is_null() {
                    out.insert("error".into(), err.clone());
                }
            }
            for (k, v) in map {
                if k != "errorMessage" && k != "error" {
                    out.insert(k.clone(), v.clone());
                }
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

async fn get_table_relationships(settings: &Settings, args: &Map<String, Value>) -> ToolOutcome {
    let path: Vec<String> = match args.get("path") {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|v| v.as_str().map(|s| s.to_string()))
            .collect(),
        _ => return ToolOutcome::error_text("missing required argument: path"),
    };
    if !ai_tools::is_semantic_layer_enabled(settings) {
        return ToolOutcome::success_json(&json!({
            "error": "Semantic layer is not enabled (dremio.enable_semantic_layer)."
        }));
    }
    let result = ai_tools::invoke_tool(settings, "getTableRelationShips", json!({"path": path})).await;
    if let Some(err) = result.error {
        return ToolOutcome::success_json(&json!({"error": err}));
    }
    ToolOutcome::success_json(&json!({"result": result.result.map(|r| normalize_result_value(&r))}))
}

async fn discover_dynamic_tools(settings: &Settings) -> ToolOutcome {
    let enabled = settings
        .dremio
        .as_ref()
        .map(|d| d.enable_remote_tools())
        .unwrap_or(true);
    if !enabled {
        return ToolOutcome::success_text("Remote tools are not enabled.");
    }
    let result = ai_tools::list_tools(settings).await;
    let value = serde_json::to_value(&result).unwrap_or(Value::Null);
    ToolOutcome::success_text(compact(&value))
}

async fn call_dynamic_tool(settings: &Settings, args: &Map<String, Value>) -> ToolOutcome {
    let enabled = settings
        .dremio
        .as_ref()
        .map(|d| d.enable_remote_tools())
        .unwrap_or(true);
    if !enabled {
        return ToolOutcome::success_text("Remote tools are not enabled.");
    }
    let tool_name = match required_str(args, "tool_name") {
        Ok(n) => n,
        Err(e) => return e,
    };
    let tool_args: Value = match args.get("tool_arguments") {
        Some(Value::String(s)) => match serde_json::from_str::<Value>(s) {
            Ok(v) => v,
            Err(e) => {
            return ToolOutcome::success_text(format!(
                "Invalid JSON in tool_arguments: {}",
                python_json_error(s, &e)
            ));
        }
        },
        Some(v) => v.clone(),
        None => return ToolOutcome::error_text("missing required argument: tool_arguments"),
    };
    let result: InvokeToolResponse = ai_tools::invoke_tool(settings, &tool_name, tool_args).await;
    ToolOutcome::success_text(result.to_json_exclude_none())
}

fn relevant_metrics() -> Value {
    json!({
        "jobs_total": "Total number of jobs executed in the Dremio cluster",
        "jobs_failed_total": "Total number of failed jobs executed in the Dremio cluster",
        "jobs_command_pool_queue_size": "Total number of jobs queued before planning",
        "jvm_gc_pause_seconds": "Indicates how long the JVM was paused for garbage collection, and also is a rubric to know if the system is in use",
        "memory_heap_usage": "Indicates the amount of memory used by the JVM",
        "memory_heap_committed": "Indicates the amount of memory committed by the JVM",
        "dremio_engine_executors": "Number of executors running in the Dremio engine. It correlates to dremio_engine_replica_running using engine_id label",
        "dremio_engine_replica_running": "Number of running replicas in the Dremio engine. It correlates to dremio_engine_executors using engine_id label",
    })
}

async fn get_metric_schema(settings: &Settings, args: &Map<String, Value>) -> ToolOutcome {
    let metric = match required_str(args, "metric") {
        Ok(m) => m,
        Err(e) => return e,
    };
    match vm::get_metrics_schema(settings, &metric).await {
        Ok(v) => ToolOutcome::success_json(&v),
        Err(e) => ToolOutcome::tool_error("GetMetricSchema", e),
    }
}

async fn run_promql(settings: &Settings, args: &Map<String, Value>) -> ToolOutcome {
    let promql_query = match required_str(args, "promql_query") {
        Ok(q) => q,
        Err(e) => return e,
    };
    match vm::run_promql_rows(settings, &promql_query).await {
        Ok(rows) => ToolOutcome::success_list_blocks(rows),
        Err(e) => ToolOutcome::tool_error("RunPromQL", e),
    }
}

async fn get_description_of_table_or_schema(settings: &Settings, args: &Map<String, Value>) -> ToolOutcome {
    let names = match arg_string_or_list(args, "name") {
        Ok(n) => n,
        Err(e) => return e,
    };
    let targets: Vec<PathOrId> = names.into_iter().map(PathOrId::PathText).collect();
    match catalog::get_descriptions(settings, targets, false).await {
        Ok(v) => ToolOutcome::success_json(&v),
        Err(e) => ToolOutcome::tool_error("GetDescriptionOfTableOrSchema", e),
    }
}

/// Python `Hints.invoke()` — returns the docstring text.
pub fn hints_text() -> String {
    DOC_HINTS.to_string()
}


/// Translate a serde_json parse error into the shape Python's `json.loads`
/// produces for the common case of a non-JSON first token (e.g.
/// "Expecting value: line 1 column 1 (char 0)").
fn python_json_error(input: &str, err: &serde_json::Error) -> String {
    let bytes = input.as_bytes();
    let mut pos = 0usize;
    while pos < bytes.len() && (bytes[pos] as char).is_whitespace() {
        pos += 1;
    }
    let rest = &input[pos..];
    let literal_ok = rest.starts_with("true") || rest.starts_with("false") || rest.starts_with("null");
    let bad_start = pos >= bytes.len()
        || !(matches!(bytes[pos], b'{' | b'[' | b'"' | b'-' | b'0'..=b'9') || literal_ok);
    if bad_start {
        let prefix = &input[..pos];
        let line = prefix.matches('\n').count() + 1;
        let column = pos - prefix.rfind('\n').map(|i| i + 1).unwrap_or(0) + 1;
        return format!("Expecting value: line {line} column {column} (char {pos})");
    }
    err.to_string()
}

/// Dispatch a tool call. `settings` should already include request-scoped
/// overrides for secured tools.
pub async fn call_tool(settings: &Settings, name: &str, args: &Map<String, Value>) -> ToolOutcome {
    let outcome = match name {
        "RunSqlQuery" => run_sql_query(settings, args).await,
        "BuildUsageReport" => build_usage_report(settings, args).await,
        "GetUsefulSystemTableNames" => ToolOutcome::success_json(&useful_system_table_names()),
        "GetSchemaOfTable" => get_schema_of_table(settings, args).await,
        "GetTableOrViewLineage" => get_table_or_view_lineage(settings, args).await,
        "SearchTableAndViews" => search_table_and_views(settings, args).await,
        "SearchMetrics" => search_metrics(settings, args).await,
        "GetTableRelationships" => get_table_relationships(settings, args).await,
        "DiscoverDynamicTools" => discover_dynamic_tools(settings).await,
        "CallDynamicTool" => call_dynamic_tool(settings, args).await,
        "GetRelevantMetrics" => ToolOutcome::success_json(&relevant_metrics()),
        "GetMetricSchema" => get_metric_schema(settings, args).await,
        "RunPromQL" => run_promql(settings, args).await,
        "GetDescriptionOfTableOrSchema" => get_description_of_table_or_schema(settings, args).await,
        other => ToolOutcome::error_text(format!("Unknown tool: {other}")),
    };
    outcome
}

/// Wraps `call_tool` with the same Prometheus metrics as Python's
/// `with_metrics` decorator. Returns the outcome and updates counters.
pub async fn call_tool_with_metrics(settings: &Settings, name: &str, args: &Map<String, Value>) -> ToolOutcome {
    let m = metrics();
    // Python's prometheus_client stringifies a `None` label value as "None".
    let project_id = settings
        .dremio
        .as_ref()
        .and_then(|d| d.project_id())
        .unwrap_or_else(|| "None".to_string());
    m.invocation_counter
        .with_label_values(&[name, &project_id])
        .inc();
    let start = Instant::now();
    let outcome = call_tool(settings, name, args).await;
    let elapsed = start.elapsed().as_secs_f64();
    m.invocation_duration
        .with_label_values(&[name, &project_id])
        .observe(elapsed);
    let bytes = outcome.text.len() + outcome.structured.as_ref().map(|s| compact(s).len()).unwrap_or(0);
    m.tool_response_bytes
        .with_label_values(&[name, &project_id])
        .observe(bytes as f64);
    // Python's `_tool_result_is_error` also counts dict results carrying a
    // truthy top-level "error" key (e.g. lineage failures, disabled semantic layer).
    let result_is_error = outcome.is_error
        || serde_json::from_str::<Value>(&outcome.text)
            .ok()
            .and_then(|v| v.get("error").cloned())
            .map(|e| match e {
                Value::Null => false,
                Value::Bool(b) => b,
                Value::String(s) => !s.is_empty(),
                _ => true,
            })
            .unwrap_or(false);
    if result_is_error {
        m.tool_result_errors
            .with_label_values(&[name, &project_id])
            .inc();
    }
    outcome
}

/// Mapping of Dremio AI tool names to the local MCP tools they supersede.
pub fn mcp_tools_replaced_by_remote(remote_tool_names: &[String]) -> Vec<String> {
    const EQUIVALENTS: [(&str, &str); 7] = [
        ("runSql", "RunSqlQuery"),
        ("getTableOrViewSchema", "GetSchemaOfTable"),
        ("getLineage", "GetTableOrViewLineage"),
        ("searchViewsAndTables", "SearchTableAndViews"),
        ("getWiki", "GetDescriptionOfTableOrSchema"),
        ("searchMetrics", "SearchMetrics"),
        ("getTableRelationships", "GetTableRelationships"),
    ];
    let mut out: Vec<String> = remote_tool_names.to_vec();
    for (remote, local) in EQUIVALENTS {
        if remote_tool_names.iter().any(|n| n == remote) {
            out.push(local.to_string());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings_with_dml(allow: Option<bool>) -> Settings {
        let yaml = format!(
            "dremio:\n  uri: http://localhost:9047\n  pat: p\n  allow_dml: {}\n",
            allow.map(|b| b.to_string()).unwrap_or("false".into())
        );
        crate::settings::settings_from_sources(Some(&yaml), &Default::default()).unwrap()
    }

    #[test]
    fn select_allowed_dml_rejected() {
        let s = settings_with_dml(None);
        assert!(ensure_query_allowed(&s, "SELECT * FROM t").is_ok());
        assert!(ensure_query_allowed(&s, "WITH x AS (SELECT 1) SELECT * FROM x").is_ok());
        assert!(ensure_query_allowed(&s, "SELECT 1 UNION ALL SELECT 2").is_ok());
        assert!(ensure_query_allowed(&s, "DROP TABLE t").is_err());
        assert!(ensure_query_allowed(&s, "SELECT * FROM t; DELETE FROM t").is_err());
        assert!(ensure_query_allowed(&s, "not valid sql %%% select").is_ok());
        assert!(ensure_query_allowed(&s, "not valid insert into x").is_err());
    }

    #[test]
    fn allow_dml_bypasses_check() {
        let s = settings_with_dml(Some(true));
        assert!(ensure_query_allowed(&s, "DROP TABLE t").is_ok());
    }

    #[test]
    fn sql_payload_truncation_message() {
        let msg = partial_result_message(2, 5, 204_800);
        assert!(msg.contains("204,800-byte response size limit"));
        assert!(msg.starts_with("Partial result: showing the first 2 of 5 rows"));
        let msg0 = partial_result_message(0, 5, 204_800);
        assert!(msg0.contains("even a single row exceeds"));
    }

    #[test]
    fn fit_sql_payload_drops_rows_until_fits() {
        let records = vec![
            json!({"a": "x"}),
            json!({"b": "y".repeat(1000)}),
        ];
        // The metadata-only response is always returned even when the limit is
        // tiny; rows are dropped until the payload fits (or none remain).
        let (payload, _text) = fit_sql_payload(records.clone(), 2, 60);
        assert!(payload["truncated"].as_bool().unwrap());
        assert!(payload["result"].as_array().unwrap().len() < 2);
        assert_eq!(payload["total_rows"], 2);
        // With 0 (unlimited) nothing is dropped and no truncation metadata is added.
        let (payload2, text2) = fit_sql_payload(vec![json!({"a": 1})], 1, 0);
        assert_eq!(payload2, json!({"result": [{"a": 1}]}));
        assert!(text2.len() < 40);
        // Find a limit that fits exactly one row (with its truncation metadata).
        let mut found = None;
        for limit in 1..4000i64 {
            let (payload3, text3) = fit_sql_payload(records.clone(), 2, limit);
            if payload3["result"].as_array().unwrap().len() == 1 && text3.len() as i64 <= limit {
                found = Some(payload3);
                break;
            }
        }
        let payload3 = found.expect("a limit fitting one row should exist");
        assert_eq!(payload3["returned_rows"], 1);
        assert_eq!(payload3["truncated"], true);
    }

    #[test]
    fn tool_visibility_matches_python_rules() {
        let yaml = "dremio:\n  uri: http://localhost:9047\n  pat: p\n  enable_search: false\ntools:\n  server_mode: FOR_SELF,FOR_DATA_PATTERNS,FOR_PROMETHEUS\n";
        let s = crate::settings::settings_from_sources(Some(yaml), &Default::default()).unwrap();
        let names: Vec<&str> = enabled_tools(s.tools.server_mode, &s)
            .iter()
            .map(|t| t.name)
            .collect();
        assert!(names.contains(&"RunSqlQuery"));
        assert!(names.contains(&"GetSchemaOfTable"));
        assert!(names.contains(&"RunPromQL"));
        assert!(!names.contains(&"SearchTableAndViews")); // experimental gated by enable_search
        assert!(!names.contains(&"BuildUsageReport")); // requires cloud project_id
        assert!(!names.contains(&"SearchMetrics"));
    }

    #[test]
    fn search_enabled_cloud_exposes_usage_report() {
        let yaml = "dremio:\n  uri: https://api.dremio.cloud\n  pat: p\n  project_id: 11111111-2222-3333-4444-555555555555\n  enable_search: true\n  enable_remote_tools: true\ntools:\n  server_mode: FOR_SELF,FOR_DATA_PATTERNS,DYNAMIC_REMOTE_TOOLS\n";
        let s = crate::settings::settings_from_sources(Some(yaml), &Default::default()).unwrap();
        let names: Vec<&str> = enabled_tools(s.tools.server_mode, &s)
            .iter()
            .map(|t| t.name)
            .collect();
        assert!(names.contains(&"SearchTableAndViews"));
        assert!(names.contains(&"BuildUsageReport"));
        assert!(names.contains(&"DiscoverDynamicTools"));
    }

    #[test]
    fn remote_tools_replacement_map() {
        let replaced = mcp_tools_replaced_by_remote(&["runSql".into(), "customTool".into()]);
        assert!(replaced.contains(&"RunSqlQuery".to_string()));
        assert!(replaced.contains(&"customTool".to_string()));
        assert!(!replaced.contains(&"GetSchemaOfTable".to_string()));
    }
}
