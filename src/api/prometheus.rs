// Ported from dremio/dremio-mcp (https://github.com/dremio/dremio-mcp),
// Copyright 2025 Dremio Corporation, licensed under the Apache License, Version 2.0.
// Modified and re-implemented in Rust; see LICENSE and NOTICE.

use crate::api::transport::{send, ApiError, RequestSpec};
use crate::settings::{HttpRetry, Settings};
use chrono::TimeZone;
use serde_json::{json, Map, Value};

fn prometheus_config(settings: &Settings) -> Result<(String, String), ApiError> {
    let p = settings
        .prometheus
        .as_ref()
        .ok_or_else(|| ApiError::Config("Prometheus is not configured".into()))?;
    if p.uri.is_empty() {
        return Err(ApiError::Config("Prometheus URI is not configured".into()));
    }
    Ok((p.uri.trim_end_matches('/').to_string(), p.token.clone()))
}

/// `vm.get_promql_result(query, start="-7d", step="1h")`.
pub async fn get_promql_result(
    settings: &Settings,
    query: &str,
    start: Option<&str>,
    end: Option<&str>,
    step: Option<&str>,
) -> Result<Value, ApiError> {
    let (uri, token) = prometheus_config(settings)?;
    let mut params: Vec<(String, String)> = vec![("query".into(), query.to_string())];
    if let Some(s) = start {
        params.push(("start".into(), s.to_string()));
    }
    if let Some(st) = step {
        params.push(("step".into(), st.to_string()));
    }
    if let Some(e) = end {
        params.push(("end".into(), e.to_string()));
    }
    let retry = HttpRetry::default();
    let value = send(
        RequestSpec::get(format!("{uri}/api/v1/query_range"), &token, &retry).params(&params),
    )
    .await?;
    let status = value.get("status").and_then(|s| s.as_str()).unwrap_or("error");
    if status == "error" {
        let message = value
            .get("error")
            .and_then(|e| e.as_str())
            .unwrap_or("PromQL query failed");
        return Err(ApiError::Transport(message.to_string()));
    }
    Ok(value)
}

fn format_timestamp(ts: f64) -> String {
    let secs = ts.trunc() as i64;
    match chrono::Local.timestamp_opt(secs, 0).single() {
        Some(dt) => dt.naive_local().format("%Y-%m-%dT%H:%M:%S").to_string(),
        None => format!("{secs}"),
    }
}

fn labels_string(metric: &Map<String, Value>) -> String {
    metric
        .iter()
        .filter(|(k, _)| !k.starts_with("__"))
        .map(|(k, v)| {
            format!(
                "{k}={}",
                v.as_str().map(|s| s.to_string()).unwrap_or_else(|| v.to_string())
            )
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// `RunPromQL` result: matrix results -> records with `time`, `value`, `labels`, `name`.
pub async fn run_promql_rows(settings: &Settings, promql_query: &str) -> Result<Vec<Value>, ApiError> {
    let response = get_promql_result(settings, promql_query, Some("-7d"), None, Some("1h")).await?;
    let data = response.get("data").cloned().unwrap_or(Value::Null);
    let result_type = data.get("resultType").and_then(|v| v.as_str()).unwrap_or("");
    let results = data
        .get("result")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut rows: Vec<Value> = Vec::new();
    if result_type == "matrix" {
        for item in results {
            let metric = item.get("metric").and_then(|m| m.as_object()).cloned().unwrap_or_default();
            let labels = labels_string(&metric);
            let name = metric.get("__name__").cloned().unwrap_or(Value::Null);
            let values = item.get("values").and_then(|v| v.as_array()).cloned().unwrap_or_default();
            for pair in values {
                if let Some(arr) = pair.as_array() {
                    if arr.len() >= 2 {
                        let ts: f64 = match &arr[0] {
                            Value::Number(n) => n.as_f64().unwrap_or(0.0),
                            Value::String(s) => s.parse().unwrap_or(0.0),
                            _ => 0.0,
                        };
                        let val: f64 = match &arr[1] {
                            Value::Number(n) => n.as_f64().unwrap_or(0.0),
                            Value::String(s) => s.parse().unwrap_or(0.0),
                            _ => 0.0,
                        };
                        let mut row = Map::new();
                        row.insert("time".into(), Value::String(format_timestamp(ts)));
                        row.insert("value".into(), json!(val));
                        row.insert("labels".into(), Value::String(labels.clone()));
                        row.insert("name".into(), name.clone());
                        rows.push(Value::Object(row));
                    }
                }
            }
        }
    } else if result_type == "vector" {
        for item in results {
            let metric = item.get("metric").and_then(|m| m.as_object()).cloned().unwrap_or_default();
            let labels = labels_string(&metric);
            let name = metric.get("__name__").cloned().unwrap_or(Value::Null);
            if let Some(arr) = item.get("value").and_then(|v| v.as_array()) {
                if arr.len() >= 2 {
                    let ts: f64 = match &arr[0] {
                        Value::Number(n) => n.as_f64().unwrap_or(0.0),
                        Value::String(s) => s.parse().unwrap_or(0.0),
                        _ => 0.0,
                    };
                    let val: f64 = match &arr[1] {
                        Value::Number(n) => n.as_f64().unwrap_or(0.0),
                        Value::String(s) => s.parse().unwrap_or(0.0),
                        _ => 0.0,
                    };
                    let mut row = Map::new();
                    row.insert("time".into(), Value::String(format_timestamp(ts)));
                    row.insert("value".into(), json!(val));
                    row.insert("labels".into(), Value::String(labels));
                    row.insert("name".into(), name);
                    rows.push(Value::Object(row));
                }
            }
        }
    }
    Ok(rows)
}

/// `vm.get_metrics_schema(metric)` — returns the label map of the first result.
pub async fn get_metrics_schema(settings: &Settings, metric: &str) -> Result<Value, ApiError> {
    let response = get_promql_result(settings, metric, Some("-30m"), None, None).await?;
    let result_type = response
        .get("data")
        .and_then(|d| d.get("resultType"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let first = response
        .get("data")
        .and_then(|d| d.get("result"))
        .and_then(|r| r.as_array())
        .and_then(|a| a.first())
        .cloned();
    match first {
        Some(item) => {
            // Matrix items carry `metric`; instant vectors too. Scalars/strings
            // have no label map in Python's converted data either.
            if result_type == "scalar" || result_type == "string" {
                return Ok(json!({}));
            }
            Ok(item.get("metric").cloned().unwrap_or_else(|| json!({})))
        }
        None => Ok(json!({})),
    }
}
