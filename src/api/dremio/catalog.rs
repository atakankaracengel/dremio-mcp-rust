// Ported from dremio/dremio-mcp (https://github.com/dremio/dremio-mcp),
// Copyright 2025 Dremio Corporation, licensed under the Apache License, Version 2.0.
// Modified and re-implemented in Rust; see LICENSE and NOTICE.

use crate::api::dremio::{endpoint_v3, get_json, split_path};
use crate::api::transport::ApiError;
use crate::settings::Settings;
use futures::future::join_all;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeSet, HashSet};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LineageEntity {
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub path: Vec<String>,
    #[serde(rename = "type", default)]
    pub entity_type: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LineageEdgeEnd {
    #[serde(rename = "entityId")]
    pub entity_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LineageEdge {
    pub upstream: LineageEdgeEnd,
    pub downstream: LineageEdgeEnd,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LineageResponse {
    #[serde(default)]
    pub entities: Vec<LineageEntity>,
    #[serde(rename = "sourceEdges", default)]
    pub source_edges: Vec<LineageEdge>,
    #[serde(rename = "datasetEdges", default)]
    pub dataset_edges: Vec<LineageEdge>,
}

fn catalog_endpoint(settings: &Settings) -> String {
    format!("{}/catalog", endpoint_v3(settings))
}

fn bool_param(name: &str, value: bool) -> (String, String) {
    (name.to_string(), if value { "true".to_string() } else { "false".to_string() })
}

pub async fn get_lineage(
    settings: &Settings,
    dataset_id_or_path: &str,
    remove_catalog_name: bool,
) -> Result<Value, ApiError> {
    let mut target = dataset_id_or_path.to_string();
    if target.contains('.') {
        let response = get_schema(settings, &PathOrId::PathText(target.clone()), false, false, false, true).await?;
        target = response
            .get("id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ApiError::Deserialization("Catalog response is missing `id`".into()))?
            .to_string();
    }
    let params = [bool_param("removeCatalogName", remove_catalog_name)];
    let value = get_json(
        settings,
        &format!("{}/{}/lineage", catalog_endpoint(settings), target),
        &params,
    )
    .await?;
    let parsed: LineageResponse = serde_json::from_value(value)
        .map_err(|e| ApiError::Deserialization(format!("Unable to parse lineage response: {e}")))?;
    serde_json::to_value(parsed).map_err(|e| ApiError::Deserialization(e.to_string()))
}

#[derive(Debug, Clone)]
pub enum PathOrId {
    Path(Vec<String>),
    PathText(String),
    Id(String),
}

impl PathOrId {
    fn components(&self) -> Vec<String> {
        match self {
            PathOrId::Path(p) => p.clone(),
            PathOrId::PathText(s) => split_path(s),
            PathOrId::Id(id) => vec![id.clone()],
        }
    }
}

/// Mirrors `catalog.get_schema`. When `by_id` is true the path/id is appended
/// as an id segment, otherwise `by-path/{components joined by /}` is used.
pub async fn get_schema(
    settings: &Settings,
    target: &PathOrId,
    by_id: bool,
    include_tags: bool,
    flatten: bool,
    remove_catalog_name: bool,
) -> Result<Value, ApiError> {
    let endpoint = catalog_endpoint(settings);
    let params = [bool_param("removeCatalogName", remove_catalog_name)];
    let url = if by_id {
        let id = match target {
            PathOrId::Id(id) => id.clone(),
            PathOrId::PathText(s) => s.clone(),
            PathOrId::Path(p) => p.join("."),
        };
        format!("{endpoint}/{id}")
    } else {
        let comps = target.components();
        format!("{endpoint}/by-path/{}", comps.join("/"))
    };
    let mut schema = get_json(settings, &url, &params).await?;
    if !include_tags {
        return Ok(schema);
    }
    let id = schema
        .get("id")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let extras = [("tag", "tags", "tags"), ("wiki", "description", "text")];
    let id_opt = id.clone();
    let settings_owned = settings.clone();
    let fetched = join_all(extras.iter().map(|(suffix, _, _)| {
        let settings_ref = &settings_owned;
        let endpoint_clone = endpoint.clone();
        let id_for_call = id_opt.clone();
        async move {
            let Some(id) = id_for_call else {
                return Value::Null;
            };
            match get_json(
                settings_ref,
                &format!("{endpoint_clone}/{id}/collaboration/{suffix}"),
                &[],
            )
            .await
            {
                Ok(v) => v,
                Err(_) => Value::Null,
            }
        }
    }))
    .await;

    if let Some(obj) = schema.as_object_mut() {
        for ((_, key, inner), result) in extras.iter().zip(fetched.into_iter()) {
            let val = result.get(*inner).cloned().unwrap_or(Value::Null);
            obj.insert((*key).to_string(), val);
        }
    }
    if flatten {
        let mut out = Map::new();
        let mut fields = Map::new();
        if let Some(arr) = schema.get("fields").and_then(|v| v.as_array()) {
            for c in arr {
                let name = c.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let type_name = c
                    .get("type")
                    .and_then(|t| t.get("name").and_then(|v| v.as_str().map(|s| s.to_string()).or_else(|| t.as_str().map(|s| s.to_string()))))
                    .unwrap_or_else(|| "unknown".to_string());
                fields.insert(name.to_string(), Value::String(type_name));
            }
        }
        out.insert("schema".into(), Value::Object(fields));
        for (_, key, _) in extras.iter() {
            if let Some(v) = schema.get(*key) {
                if !v.is_null() && v.as_str().map(|s| !s.is_empty()).unwrap_or(true) {
                    out.insert((*key).to_string(), v.clone());
                }
            }
        }
        schema = Value::Object(out);
    }
    Ok(schema)
}

pub async fn get_schemas(
    settings: &Settings,
    targets: &[PathOrId],
    by_id: bool,
    include_tags: bool,
    flatten: bool,
) -> Vec<Result<Value, ApiError>> {
    join_all(targets.iter().map(|t| get_schema(settings, t, by_id, include_tags, flatten, true))).await
}

fn to_str_path(path: &[String]) -> String {
    path.iter()
        .map(|p| format!("\"{p}\""))
        .collect::<Vec<_>>()
        .join(".")
}

fn extract_description(schema: &Value) -> Option<Value> {
    let obj = schema.as_object()?;
    let mut d = Map::new();
    for key in ["description", "tags"] {
        if let Some(v) = obj.get(key) {
            d.insert(key.to_string(), v.clone());
        }
    }
    let truthy = |v: Option<&Value>| match v {
        Some(Value::Null) | None => false,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Bool(b)) => *b,
        _ => true,
    };
    if truthy(d.get("description")) || truthy(d.get("tags")) {
        Some(Value::Object(d))
    } else {
        None
    }
}

fn path_components(path: &[String]) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    let mut current: Vec<String> = Vec::new();
    for p in path {
        current.push(p.clone());
        out.push(current.clone());
    }
    out
}

/// Mirrors `catalog.get_descriptions`: walks up parent schemas for each
/// requested name and returns `{ "path.with.quotes" | name: { description?, tags? } }`.
pub async fn get_descriptions(
    settings: &Settings,
    names: Vec<PathOrId>,
    by_id: bool,
) -> Result<Value, ApiError> {
    let mut components: HashSet<Vec<String>> = HashSet::new();
    let mut result = Map::new();
    let mut current: Vec<PathOrId> = names;

    loop {
        let schemas = get_schemas(settings, &current, by_id, true, false).await;
        let mut rest: BTreeSet<Vec<String>> = BTreeSet::new();
        for s in schemas.into_iter().flatten() {
            if let Some(desc) = extract_description(&s) {
                if s.get("path").is_none() {
                    if let Some(id) = s.get("id").and_then(|v| v.as_str()) {
                        components.insert(vec![id.to_string()]);
                        if let Some(name) = s.get("name").and_then(|v| v.as_str()) {
                            result.insert(name.to_string(), desc.clone());
                        }
                    }
                }
                if let Some(path) = s.get("path").and_then(|v| v.as_array()) {
                    let path_vec: Vec<String> = path
                        .iter()
                        .filter_map(|p| p.as_str().map(|s| s.to_string()))
                        .collect();
                    result.insert(to_str_path(&path_vec), desc);
                }
            }
            if let Some(path) = s.get("path").and_then(|v| v.as_array()) {
                let path_vec: Vec<String> = path
                    .iter()
                    .filter_map(|p| p.as_str().map(|s| s.to_string()))
                    .collect();
                if path_vec.len() > 1 {
                    for comp in path_components(&path_vec[..path_vec.len() - 1]) {
                        rest.insert(comp);
                    }
                }
            }
        }
        let remaining: Vec<Vec<String>> = rest
            .into_iter()
            .filter(|c| !components.contains(c))
            .collect();
        if remaining.is_empty() {
            break;
        }
        for r in &remaining {
            components.insert(r.clone());
        }
        current = remaining.into_iter().map(PathOrId::Path).collect();
    }
    Ok(Value::Object(result))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoted_path_formatting() {
        let p = vec!["Samples".to_string(), "s".to_string(), "t".to_string()];
        assert_eq!(to_str_path(&p), "\"Samples\".\"s\".\"t\"");
    }

    #[test]
    fn lineage_serialization_uses_aliases() {
        let l = LineageResponse {
            entities: vec![LineageEntity {
                id: "e1".into(),
                name: None,
                path: vec!["a".into()],
                entity_type: Some("DATASET".into()),
            }],
            source_edges: vec![LineageEdge {
                upstream: LineageEdgeEnd { entity_id: "u".into() },
                downstream: LineageEdgeEnd { entity_id: "d".into() },
            }],
            dataset_edges: vec![],
        };
        let v = serde_json::to_value(l).unwrap();
        assert_eq!(v["sourceEdges"][0]["upstream"]["entityId"], "u");
        assert!(v["entities"][0].get("name").is_some());
    }
}
