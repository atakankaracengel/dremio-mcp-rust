// Ported from dremio/dremio-mcp (https://github.com/dremio/dremio-mcp),
// Copyright 2025 Dremio Corporation, licensed under the Apache License, Version 2.0.
// Modified and re-implemented in Rust; see LICENSE and NOTICE.

use crate::api::dremio::catalog::{get_schema, PathOrId};
use crate::api::dremio::post_json;
use crate::api::transport::ApiError;
use crate::settings::Settings;
use futures::future::join_all;
use serde_json::{json, Map, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Category {
    Table,
    View,
}

impl Category {
    pub fn as_str(&self) -> &'static str {
        match self {
            Category::Table => "TABLE",
            Category::View => "VIEW",
        }
    }
}

/// A flattened search result row, equivalent to `EnterpriseSearchCatalogObject.as_df_dict()`
/// plus the `not_found` column added by `get_search_results(use_df=True)`.
#[derive(Debug, Clone)]
pub struct SearchRow {
    pub path: Option<Vec<String>>,
    pub name: Option<String>,
    pub entity_type: Option<String>,
    pub tags: Option<String>,
    pub description: Option<String>,
    pub schema: Option<Value>,
    pub not_found: bool,
}

impl SearchRow {
    pub fn to_json_map(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert(
            "path".into(),
            self.path
                .clone()
                .map(|p| Value::Array(p.into_iter().map(Value::String).collect()))
                .unwrap_or(Value::Null),
        );
        m.insert("name".into(), self.name.clone().map(Value::String).unwrap_or(Value::Null));
        m.insert("type".into(), self.entity_type.clone().map(Value::String).unwrap_or(Value::Null));
        m.insert("tags".into(), self.tags.clone().map(Value::String).unwrap_or(Value::Null));
        m.insert("description".into(), self.description.clone().map(Value::String).unwrap_or(Value::Null));
        m.insert("schema".into(), self.schema.clone().unwrap_or(Value::Null));
        m.insert("not_found".into(), Value::Bool(self.not_found));
        m
    }
}

fn search_endpoint(settings: &Settings) -> String {
    match settings.dremio.as_ref().and_then(|d| d.project_id()) {
        Some(pid) => format!("/v0/projects/{pid}/search"),
        None => "/api/v3/search".to_string(),
    }
}

fn quoted_name(path: &[String]) -> String {
    path.iter()
        .map(|p| format!("\"{p}\""))
        .collect::<Vec<_>>()
        .join(".")
}

/// Calls `/search` for one category and populates schemas via `/catalog/by-path`.
pub async fn get_search_results(
    settings: &Settings,
    query: &str,
    category: Category,
    max_results: usize,
) -> Result<Vec<SearchRow>, ApiError> {
    let endpoint = search_endpoint(settings);
    let filter = format!("category in [\"{}\"]", category.as_str());
    let params = [("removeCatalogName".to_string(), "true".to_string())];

    let mut collected: Vec<Value> = Vec::new();
    let mut page_token: Option<String> = None;
    loop {
        let mut body = json!({
            "maxResults": max_results,
            "filter": filter,
            "query": query,
        });
        if let Some(obj) = body.as_object_mut() {
            if let Some(token) = &page_token {
                obj.insert("pageToken".into(), Value::String(token.clone()));
            }
        }
        let response = post_json(settings, &endpoint, Some(&body), &params).await?;
        let results = response
            .get("results")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let error = response.get("errorMessage").and_then(|v| v.as_str());
        let more = response.get("moreInfo").and_then(|v| v.as_str());
        let next_token = response
            .get("nextPageToken")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        if results.is_empty() || error.is_some() || more.is_some() || collected.len() > max_results {
            break;
        }
        let rem = (collected.len() as i64 - max_results as i64).unsigned_abs() as usize;
        for r in results.iter().take(rem) {
            let cat = r.get("category").and_then(|v| v.as_str()).unwrap_or("");
            if cat == "TABLE" || cat == "VIEW" {
                collected.push(r.clone());
            }
        }
        match next_token {
            Some(token) if collected.len() < max_results => {
                page_token = Some(token);
            }
            _ => break,
        }
    }

    let settings_owned = settings.clone();
    let populated = join_all(collected.iter().map(|item| {
        let settings_ref = &settings_owned;
        async move {
            let path: Vec<String> = item
                .get("catalogObject")
                .and_then(|c| c.get("path"))
                .and_then(|p| p.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            let mut schema: Option<Value> = None;
            if !path.is_empty() {
                if let Ok(data) = get_schema(settings_ref, &PathOrId::Path(path), false, true, true, true).await {
                    schema = data.get("schema").cloned();
                }
            }
            (item.clone(), schema)
        }
    }))
    .await;

    let mut rows = Vec::new();
    for (item, populated_schema) in populated {
        let catalog = item.get("catalogObject").cloned().unwrap_or(Value::Null);
        let path: Option<Vec<String>> = catalog
            .get("path")
            .and_then(|p| p.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect()
            });
        let labels: Vec<String> = catalog
            .get("labels")
            .and_then(|l| l.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default();
        let schema = populated_schema.or_else(|| catalog.get("schema").cloned());
        rows.push(SearchRow {
            name: path.as_ref().map(|p| quoted_name(p)),
            path,
            entity_type: catalog
                .get("type")
                .and_then(|t| t.as_str())
                .map(|s| s.to_string()),
            tags: Some(labels.join(",")),
            description: catalog
                .get("wiki")
                .and_then(|w| w.as_str())
                .map(|s| s.to_string()),
            not_found: schema.is_none(),
            schema,
        });
    }
    Ok(rows)
}
