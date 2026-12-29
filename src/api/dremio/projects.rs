// Ported from dremio/dremio-mcp (https://github.com/dremio/dremio-mcp),
// Copyright 2025 Dremio Corporation, licensed under the Apache License, Version 2.0.
// Modified and re-implemented in Rust; see LICENSE and NOTICE.

use crate::api::dremio::engines::get_engines_for_projects;
use crate::api::dremio::get_json;
use crate::api::transport::ApiError;
use crate::settings::Settings;
use chrono::{NaiveDateTime, Utc};
use serde_json::{Map, Value};

fn parse_project_timestamp(value: &Value) -> Value {
    let Some(s) = value.as_str() else {
        return value.clone();
    };
    if let Ok(dt) = NaiveDateTime::parse_from_str(s, "%a %b %d %H:%M:%S %Z %Y") {
        return Value::String(dt.and_utc().to_rfc3339());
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

/// `get_projects(..., use_df=True)` produces a DataFrame renamed `id` ->
/// `project_id`. `_flatten` collapses `credentials` to its type and
/// `last_error` to its error message.
pub async fn get_projects_flat(settings: &Settings) -> Result<Vec<Map<String, Value>>, ApiError> {
    let value = get_json(settings, "/v0/projects", &[]).await?;
    let list = value.as_array().cloned().unwrap_or_default();
    Ok(list
        .iter()
        .map(|p| {
            let mut m = Map::new();
            m.insert("project_id".into(), pick(p, "id", "id"));
            m.insert("name".into(), pick(p, "name", "name"));
            m.insert("type".into(), pick(p, "type", "type"));
            m.insert("cloud_id".into(), pick(p, "cloudId", "cloud_id"));
            m.insert("state".into(), pick(p, "state", "state"));
            m.insert("created_by".into(), pick(p, "createdBy", "created_by"));
            m.insert("modified_by".into(), pick(p, "modifiedBy", "modified_by"));
            m.insert("created_at".into(), parse_project_timestamp(&pick(p, "createdAt", "created_at")));
            m.insert("modified_at".into(), parse_project_timestamp(&pick(p, "modifiedAt", "modified_at")));
            m.insert("project_store".into(), pick(p, "projectStore", "project_store"));
            m.insert("num_engines".into(), pick(p, "numberOfEngines", "num_engines"));
            let credentials = match p.get("credentials") {
                Some(Value::Object(o)) => o.get("type").cloned().unwrap_or(Value::Null),
                Some(other) if !other.is_null() => other.clone(),
                _ => Value::Null,
            };
            m.insert("credentials".into(), credentials);
            m.insert("cloud_type".into(), pick(p, "cloudType", "cloud_type"));
            m.insert("primary_catalog".into(), pick(p, "primaryCatalogId", "primary_catalog"));
            let last_error = match p.get("lastStateError") {
                Some(Value::Object(o)) => o.get("error").cloned().unwrap_or(Value::Null),
                Some(other) if !other.is_null() => other.clone(),
                _ => Value::Null,
            };
            m.insert("last_error".into(), last_error);
            m
        })
        .collect())
}

/// `get_engines_per_project`: projects left-joined with their engines on
/// `project_id`. Column names follow the Python renames:
/// project: `name`->`project_name`, `state`->`project_state`
/// engine: `id`->`engine_id`, `state`->`engine_state`.
pub async fn get_engines_per_project(settings: &Settings) -> Result<Vec<Map<String, Value>>, ApiError> {
    let projects = get_projects_flat(settings).await?;
    let project_ids: Vec<String> = projects
        .iter()
        .filter_map(|p| p.get("project_id").and_then(|v| v.as_str()).map(|s| s.to_string()))
        .collect();
    let engines = get_engines_for_projects(settings, &project_ids).await;

    let mut engines_by_project: std::collections::HashMap<String, Vec<Map<String, Value>>> =
        std::collections::HashMap::new();
    for mut e in engines {
        if let Some(Value::String(pid)) = e.remove("project_id") {
            engines_by_project.entry(pid).or_default().push(e);
        }
    }

    let mut out = Vec::new();
    for p in projects {
        let pid = p
            .get("project_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let mut project_row = p;
        if let Some(v) = project_row.remove("name") {
            project_row.insert("project_name".into(), v);
        }
        if let Some(v) = project_row.remove("state") {
            project_row.insert("project_state".into(), v);
        }
        match engines_by_project.get(&pid) {
            Some(list) if !list.is_empty() => {
                for e in list {
                    let mut merged = project_row.clone();
                    for (k, v) in e {
                        let new_key = match k.as_str() {
                            "id" => "engine_id".to_string(),
                            "state" => "engine_state".to_string(),
                            other => other.to_string(),
                        };
                        merged.insert(new_key, v.clone());
                    }
                    out.push(merged);
                }
            }
            _ => {
                // left join: keep the project row even when it has no engines
                let mut merged = project_row;
                merged.insert("engine_id".into(), Value::Null);
                merged.insert("engine_state".into(), Value::Null);
                out.push(merged);
            }
        }
    }
    // Touch Utc so the import is used across feature combos.
    let _ = Utc::now();
    Ok(out)
}
