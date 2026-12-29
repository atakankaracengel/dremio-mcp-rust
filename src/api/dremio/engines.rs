// Ported from dremio/dremio-mcp (https://github.com/dremio/dremio-mcp),
// Copyright 2025 Dremio Corporation, licensed under the Apache License, Version 2.0.
// Modified and re-implemented in Rust; see LICENSE and NOTICE.

use crate::api::dremio::get_json;
use crate::api::transport::ApiError;
use crate::settings::Settings;
use chrono::{DateTime, NaiveDateTime, Utc};
use futures::future::join_all;
use serde_json::{Map, Value};

/// Parse Dremio's `"%a %b %d %H:%M:%S %Z %Y"` timestamp format and return the
/// ISO representation Python's pydantic `model_dump(mode="json")` would emit.
fn parse_dremio_timestamp(value: &Value) -> Value {
    let Some(s) = value.as_str() else {
        return value.clone();
    };
    if let Ok(dt) = NaiveDateTime::parse_from_str(s, "%a %b %d %H:%M:%S %Z %Y") {
        return Value::String(dt.and_utc().to_rfc3339());
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Value::String(dt.with_timezone(&Utc).to_rfc3339());
    }
    value.clone()
}

fn pick(value: &Value, camel: &str, snake: &str) -> Value {
    value
        .get(camel)
        .or_else(|| value.get(snake))
        .cloned()
        .unwrap_or(Value::Null)
}

/// Flatten a raw engine JSON object into the DataFrame-style record Python
/// produces via `Engine.model_dump()` + `_flatten`.
pub fn flatten_engine(engine: &Value) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("id".into(), pick(engine, "id", "id"));
    m.insert("name".into(), pick(engine, "name", "name"));
    m.insert("size".into(), pick(engine, "size", "size"));
    m.insert("active_replicas".into(), pick(engine, "activeReplicas", "active_replicas"));
    m.insert("min_replicas".into(), pick(engine, "minReplicas", "min_replicas"));
    m.insert("max_replicas".into(), pick(engine, "maxReplicas", "max_replicas"));
    m.insert("instance_family".into(), pick(engine, "instanceFamily", "instance_family"));
    m.insert("auto_stop_delay".into(), pick(engine, "autoStopDelaySeconds", "auto_stop_delay"));
    m.insert("queue_time_limit".into(), pick(engine, "queueTimeLimitSeconds", "queue_time_limit"));
    m.insert("runtime_limit".into(), pick(engine, "runtimeLimitSeconds", "runtime_limit"));
    m.insert("draintime_limit".into(), pick(engine, "draintimeLimitSeconds", "draintime_limit"));
    m.insert("state".into(), pick(engine, "state", "state"));
    m.insert("queried_at".into(), parse_dremio_timestamp(&pick(engine, "queriedAt", "queried_at")));
    m.insert(
        "status_changed_at".into(),
        parse_dremio_timestamp(&pick(engine, "statusChangedAt", "status_changed_at")),
    );
    m.insert("description".into(), pick(engine, "description", "description"));
    let tags = match engine.get("cloudTags").or_else(|| engine.get("tags")) {
        Some(Value::Array(list)) if !list.is_empty() => {
            let flattened: Vec<String> = list
                .iter()
                .filter_map(|t| t.as_object())
                .flat_map(|o| o.iter().map(|(k, v)| format!("{k}={}", v.as_str().map(|s| s.to_string()).unwrap_or_else(|| v.to_string()))))
                .collect();
            Value::String(flattened.join(","))
        }
        _ => Value::Array(vec![]),
    };
    m.insert("tags".into(), tags);
    m.insert("concurrency".into(), pick(engine, "maxConcurrency", "concurrency"));
    m.insert(
        "additional_info".into(),
        pick(engine, "additionalEngineStateInfo", "additional_info"),
    );
    m
}

/// Returns flattened engine records (with `project_id` added) for a single
/// project id.
pub async fn get_engines_for_project(
    settings: &Settings,
    project_id: &str,
) -> Result<Vec<Map<String, Value>>, ApiError> {
    let value = get_json(
        settings,
        &format!("/v0/projects/{project_id}/engines"),
        &[],
    )
    .await?;
    let list = value.as_array().cloned().unwrap_or_default();
    Ok(list
        .iter()
        .map(|e| {
            let mut m = flatten_engine(e);
            m.insert("project_id".into(), Value::String(project_id.to_string()));
            m
        })
        .collect())
}

/// Fetch engines for every project id in parallel, concatenating the rows.
/// Mirrors `engines.get_engines(..., project_id=list, use_df=True, add_project_id=True)`.
pub async fn get_engines_for_projects(
    settings: &Settings,
    project_ids: &[String],
) -> Vec<Map<String, Value>> {
    let results = join_all(
        project_ids
            .iter()
            .map(|pid| get_engines_for_project(settings, pid)),
    )
    .await;
    let mut out = Vec::new();
    for r in results {
        if let Ok(rows) = r {
            out.extend(rows);
        }
    }
    out
}
