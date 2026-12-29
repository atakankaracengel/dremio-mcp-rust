// Ported from dremio/dremio-mcp (https://github.com/dremio/dremio-mcp),
// Copyright 2025 Dremio Corporation, licensed under the Apache License, Version 2.0.
// Modified and re-implemented in Rust; see LICENSE and NOTICE.

use crate::api::dremio::{endpoint_ai, get_json, post_json};
use crate::api::transport::ApiError;
use crate::settings::Settings;
use futures::future::join_all;
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiTool {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default = "default_input_schema")]
    pub input_schema: Value,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

fn default_input_schema() -> Value {
    json!({"type": "object"})
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ListToolsResponse {
    #[serde(default)]
    pub tools: Vec<AiTool>,
    #[serde(default)]
    pub error: Option<String>,
}

impl ListToolsResponse {
    pub fn ok(&self) -> bool {
        self.error.is_none()
    }
}

fn parse_list_tools(value: &Value) -> Result<ListToolsResponse, ApiError> {
    let normalized = normalize_tool_list(value);
    serde_json::from_value(normalized)
        .map_err(|e| ApiError::Deserialization(format!("Unable to parse AI tools list: {e}")))
}

fn normalize_tool_list(value: &Value) -> Value {
    let mut out = value.clone();
    if let Some(tools) = out.get_mut("tools").and_then(|t| t.as_array_mut()) {
        for t in tools {
            if let Some(obj) = t.as_object_mut() {
                if let Some(schema) = obj.remove("inputSchema") {
                    obj.entry("input_schema").or_insert(schema);
                }
            }
        }
    }
    out
}

pub async fn list_tools(settings: &Settings) -> ListToolsResponse {
    let endpoint = format!("{}/ai/tools", endpoint_ai(settings));
    match get_json(settings, &endpoint, &[]).await {
        Ok(value) => parse_list_tools(&value).unwrap_or_else(|_| ListToolsResponse {
            tools: vec![],
            error: Some("Unexpected error listing AI tools".into()),
        }),
        Err(ApiError::Http { status, reason, .. }) => ListToolsResponse {
            tools: vec![],
            error: Some(ApiError::http_status_message(status, &reason)),
        },
        Err(_) => {
            tracing::warn!("Failed to list AI tools");
            ListToolsResponse {
                tools: vec![],
                error: Some("Unexpected error listing AI tools".into()),
            }
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct InvokeToolResponse {
    /// Raw `result` object. `errorMessage` from the server is normalized to
    /// the Python model field name `error` on serialization.
    pub result: Option<Value>,
    pub error: Option<String>,
}

impl InvokeToolResponse {
    pub fn ok(&self) -> bool {
        self.error.is_none()
    }
    pub fn is_empty(&self) -> bool {
        self.result.is_none() && self.error.is_none()
    }
    /// `model_dump_json(exclude_none=True)` equivalent.
    pub fn to_json_exclude_none(&self) -> String {
        let mut obj = Map::new();
        if let Some(result) = &self.result {
            obj.insert("result".into(), normalize_result(result));
        }
        if let Some(error) = &self.error {
            obj.insert("error".into(), Value::String(error.clone()));
        }
        Value::Object(obj).to_string()
    }
}

fn normalize_result(result: &Value) -> Value {
    match result {
        Value::Object(map) => {
            let mut out = Map::new();
            if let Some(err) = map.get("errorMessage") {
                if !err.is_null() {
                    out.insert("error".into(), err.clone());
                }
            } else if let Some(err) = map.get("error") {
                if !err.is_null() {
                    out.insert("error".into(), err.clone());
                }
            }
            for (k, v) in map {
                if k == "errorMessage" || k == "error" {
                    continue;
                }
                out.insert(k.clone(), v.clone());
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

fn parse_invoke_response(value: &Value) -> InvokeToolResponse {
    if value.is_null() {
        return InvokeToolResponse::default();
    }
    let obj = value.as_object();
    let result = obj.and_then(|o| o.get("result")).filter(|v| !v.is_null()).cloned();
    let error = obj
        .and_then(|o| o.get("error"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    InvokeToolResponse { result, error }
}

pub async fn invoke_tool(settings: &Settings, tool_name: &str, args: Value) -> InvokeToolResponse {
    let safe_name: String = utf8_percent_encode(tool_name, NON_ALPHANUMERIC).collect();
    let endpoint = format!("{}/ai/tools/{safe_name}:invoke", endpoint_ai(settings));
    let body = json!({"args": args});
    match post_json(settings, &endpoint, Some(&body), &[]).await {
        Ok(value) => parse_invoke_response(&value),
        Err(ApiError::Http { status, reason, .. }) => {
            tracing::warn!("Failed to invoke AI tool '{tool_name}'");
            InvokeToolResponse {
                result: None,
                error: Some(ApiError::http_status_message(status, &reason)),
            }
        }
        Err(_) => {
            tracing::warn!("Failed to invoke AI tool '{tool_name}'");
            InvokeToolResponse {
                result: None,
                error: Some(format!("Unexpected error invoking tool '{tool_name}'")),
            }
        }
    }
}

pub fn is_semantic_layer_enabled(settings: &Settings) -> bool {
    crate::api::feature_flags::bool_flag("ai_semantic_layer.enabled", false)
        || settings
            .dremio
            .as_ref()
            .map(|d| d.enable_semantic_layer())
            .unwrap_or(false)
}

/// `getTableRelationships` -> `TableRelationshipsResponse` (snake_case fields as
/// produced by pydantic `model_dump(exclude_none=True)` in SearchTableAndViews).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelationshipUsage {
    pub year: String,
    pub month: String,
    pub count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TableRelationship {
    #[serde(rename = "sourceTableId", alias = "source_table_id")]
    pub source_table_id: String,
    #[serde(rename = "sourceTableName", alias = "source_table_name")]
    pub source_table_name: String,
    #[serde(rename = "sourceTableAlias", alias = "source_table_alias", skip_serializing_if = "Option::is_none", default)]
    pub source_table_alias: Option<String>,
    #[serde(rename = "sourceColumnName", alias = "source_column_name")]
    pub source_column_name: String,
    #[serde(rename = "targetTableId", alias = "target_table_id")]
    pub target_table_id: String,
    #[serde(rename = "targetTableName", alias = "target_table_name")]
    pub target_table_name: String,
    #[serde(rename = "targetTableAlias", alias = "target_table_alias", skip_serializing_if = "Option::is_none", default)]
    pub target_table_alias: Option<String>,
    #[serde(rename = "targetColumnName", alias = "target_column_name")]
    pub target_column_name: String,
    #[serde(rename = "joinCardinality", alias = "join_cardinality", skip_serializing_if = "Option::is_none", default)]
    pub join_cardinality: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(rename = "usageMetrics", alias = "usage_metrics", default)]
    pub usage_metrics: Vec<RelationshipUsage>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TableRelationshipsResponse {
    #[serde(default)]
    pub relationships: Option<Vec<TableRelationship>>,
    #[serde(rename = "errorMessage", alias = "error", default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl TableRelationshipsResponse {
    pub fn ok(&self) -> bool {
        self.error.is_none()
    }
    pub fn is_empty(&self) -> bool {
        self.error.is_none()
            && self
                .relationships
                .as_ref()
                .map(|r| r.is_empty())
                .unwrap_or(true)
    }
    /// pydantic `model_dump(exclude_none=True)` (field names, not aliases).
    pub fn to_snake_json(&self) -> Value {
        let mut map = Map::new();
        if let Some(rels) = &self.relationships {
            let list: Vec<Value> = rels
                .iter()
                .map(|r| {
                    let mut o = Map::new();
                    o.insert("source_table_id".into(), json!(r.source_table_id));
                    o.insert("source_table_name".into(), json!(r.source_table_name));
                    if let Some(v) = &r.source_table_alias {
                        o.insert("source_table_alias".into(), json!(v));
                    }
                    o.insert("source_column_name".into(), json!(r.source_column_name));
                    o.insert("target_table_id".into(), json!(r.target_table_id));
                    o.insert("target_table_name".into(), json!(r.target_table_name));
                    if let Some(v) = &r.target_table_alias {
                        o.insert("target_table_alias".into(), json!(v));
                    }
                    o.insert("target_column_name".into(), json!(r.target_column_name));
                    if let Some(v) = &r.join_cardinality {
                        o.insert("join_cardinality".into(), json!(v));
                    }
                    if let Some(v) = &r.description {
                        o.insert("description".into(), json!(v));
                    }
                    let usage: Vec<Value> = r
                        .usage_metrics
                        .iter()
                        .map(|u| json!({"year": u.year, "month": u.month, "count": u.count}))
                        .collect();
                    o.insert("usage_metrics".into(), Value::Array(usage));
                    Value::Object(o)
                })
                .collect();
            map.insert("relationships".into(), Value::Array(list));
        }
        if let Some(err) = &self.error {
            map.insert("error".into(), json!(err));
        }
        Value::Object(map)
    }
}

fn deserialize_result<T: for<'de> Deserialize<'de>>(value: Value) -> Option<T> {
    // The extra fields of InvokeToolResponseResult (server `result` object minus
    // the errorMessage field, which becomes `error`) are validated.
    let normalized = match value {
        Value::Object(mut map) => {
            if let Some(err) = map.remove("errorMessage") {
                if !err.is_null() {
                    map.insert("errorMessage".into(), err);
                }
            }
            Value::Object(map)
        }
        other => other,
    };
    serde_json::from_value(normalized).ok()
}

/// `ai_tools.get_relationships(path)` — validated into `TableRelationshipsResponse`.
pub async fn get_relationships(
    settings: &Settings,
    path: &[String],
) -> Option<TableRelationshipsResponse> {
    let resp = invoke_tool(settings, "getTableRelationships", json!({"path": path})).await;
    if !resp.ok() {
        return None;
    }
    if resp.is_empty() {
        return Some(TableRelationshipsResponse::default());
    }
    let result = resp.result?;
    deserialize_result(result)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetricColumn {
    #[serde(rename = "tableName", alias = "table_name", default, skip_serializing_if = "Option::is_none")]
    pub table_name: Option<String>,
    #[serde(rename = "columnName", alias = "column_name")]
    pub column_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Metric {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(rename = "sqlFormula", alias = "sql_formula")]
    pub sql_formula: String,
    #[serde(default)]
    pub columns: Vec<MetricColumn>,
    #[serde(default)]
    pub synonyms: Vec<String>,
    #[serde(rename = "usageMetrics", alias = "usage_metrics", default)]
    pub usage_metrics: Vec<RelationshipUsage>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct MetricsSearchResult {
    #[serde(rename = "errorMessage", alias = "error", default)]
    pub error: Option<String>,
    #[serde(default)]
    pub metrics: Vec<Metric>,
}

impl MetricsSearchResult {
    pub fn is_empty(&self) -> bool {
        self.error.is_none() && self.metrics.is_empty()
    }
    /// pydantic `model_dump(by_alias=True, exclude_none=True)`.
    pub fn to_alias_json(&self) -> Value {
        let metrics: Vec<Value> = self
            .metrics
            .iter()
            .map(|m| {
                let mut o = Map::new();
                o.insert("name".into(), json!(m.name));
                if let Some(d) = &m.description {
                    o.insert("description".into(), json!(d));
                }
                o.insert("sqlFormula".into(), json!(m.sql_formula));
                let cols: Vec<Value> = m
                    .columns
                    .iter()
                    .map(|c| {
                        let mut co = Map::new();
                        if let Some(t) = &c.table_name {
                            co.insert("tableName".into(), json!(t));
                        }
                        co.insert("columnName".into(), json!(c.column_name));
                        Value::Object(co)
                    })
                    .collect();
                o.insert("columns".into(), Value::Array(cols));
                o.insert("synonyms".into(), json!(m.synonyms));
                let usage: Vec<Value> = m
                    .usage_metrics
                    .iter()
                    .map(|u| json!({"year": u.year, "month": u.month, "count": u.count}))
                    .collect();
                o.insert("usageMetrics".into(), Value::Array(usage));
                Value::Object(o)
            })
            .collect();
        let mut out = Map::new();
        out.insert("metrics".into(), Value::Array(metrics));
        Value::Object(out)
    }
}

pub async fn get_metrics(settings: &Settings, query: &str) -> Option<MetricsSearchResult> {
    let resp = invoke_tool(settings, "searchMetrics", json!({"query": query})).await;
    if !resp.ok() {
        return None;
    }
    if resp.is_empty() {
        return Some(MetricsSearchResult::default());
    }
    let result = resp.result?;
    let normalized = match result {
        Value::Object(mut map) => {
            if let Some(err) = map.remove("error") {
                if !err.is_null() {
                    map.insert("errorMessage".into(), err);
                }
            }
            // nested result error message
            if let Some(Value::Object(inner)) = map.get_mut("result") {
                if let Some(err) = inner.remove("error") {
                    if !err.is_null() {
                        inner.insert("errorMessage".into(), err);
                    }
                }
            }
            Value::Object(map)
        }
        other => other,
    };
    serde_json::from_value(normalized).ok()
}

const SEMANTIC_TOOL_NAMES: [&str; 2] = ["searchMetrics", "getTableRelationships"];

pub async fn get_semantic_layer_tool_descriptions(settings: &Settings) -> Vec<(String, String)> {
    let response = list_tools(settings).await;
    if response.error.is_some() || response.tools.is_empty() {
        return vec![];
    }
    response
        .tools
        .into_iter()
        .filter(|t| SEMANTIC_TOOL_NAMES.contains(&t.name.as_str()))
        .map(|t| (t.name, t.description.unwrap_or_default()))
        .collect()
}

/// Equivalent of `run_in_parallel` for relationship lookups.
pub async fn get_relationships_for_paths(
    settings: &Settings,
    paths: &[Vec<String>],
) -> Vec<(Vec<String>, TableRelationshipsResponse)> {
    let results = join_all(paths.iter().map(|p| get_relationships(settings, p))).await;
    paths
        .iter()
        .cloned()
        .zip(results)
        .filter_map(|(p, r)| r.filter(|resp| !resp.is_empty()).map(|resp| (p, resp)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relationships_serialize_snake_case() {
        let raw = json!({
            "result": {
                "relationships": [{
                    "sourceTableId": "s1",
                    "sourceTableName": "a",
                    "sourceColumnName": "id",
                    "targetTableId": "t1",
                    "targetTableName": "b",
                    "targetColumnName": "a_id",
                    "joinCardinality": "MANY_TO_ONE",
                    "usageMetrics": [{"year": "2026", "month": "1", "count": 3}]
                }]
            }
        });
        let resp = parse_invoke_response(&raw);
        let parsed: TableRelationshipsResponse = deserialize_result(resp.result.unwrap()).unwrap();
        let v = parsed.to_snake_json();
        let rel = &v["relationships"][0];
        assert_eq!(rel["source_table_id"], "s1");
        assert_eq!(rel["usage_metrics"][0]["count"], 3);
        assert!(rel.get("sourceTableAlias").is_none());
    }

    #[test]
    fn invoke_response_dumps_excluding_none() {
        let raw = json!({"result": {"value": "hello"}});
        let resp = parse_invoke_response(&raw);
        assert_eq!(resp.to_json_exclude_none(), r#"{"result":{"value":"hello"}}"#);
        let err = InvokeToolResponse { result: None, error: Some("boom".into()) };
        assert_eq!(err.to_json_exclude_none(), r#"{"error":"boom"}"#);
    }
}
