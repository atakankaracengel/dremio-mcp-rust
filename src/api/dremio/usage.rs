// Ported from dremio/dremio-mcp (https://github.com/dremio/dremio-mcp),
// Copyright 2025 Dremio Corporation, licensed under the Apache License, Version 2.0.
// Modified and re-implemented in Rust; see LICENSE and NOTICE.

use crate::api::dremio::get_json;
use crate::api::dremio::projects::get_engines_per_project;
use crate::api::transport::ApiError;
use crate::settings::Settings;
use futures::future::join_all;
use serde_json::{json, Map, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageType {
    Project,
    Engine,
}

impl UsageType {
    pub fn as_str(&self) -> &'static str {
        match self {
            UsageType::Project => "PROJECT",
            UsageType::Engine => "ENGINE",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct UsageFilter {
    pub start_time: Option<i64>,
    pub end_time: Option<i64>,
    pub id: Option<String>,
    pub project_id: Option<String>,
}

impl UsageFilter {
    fn to_filter_string(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if let Some(s) = self.start_time {
            parts.push(format!("start_time >= {s}"));
        }
        if let Some(e) = self.end_time {
            parts.push(format!("start_time <= {e}"));
        }
        if let Some(id) = &self.id {
            parts.push(format!("id == '{id}'"));
        }
        parts.join(" && ")
    }
}

#[derive(Debug, Clone, Default)]
pub struct UsageParams {
    pub max_results: Option<usize>,
    pub frequency: Option<String>,
    pub group_by: Option<UsageType>,
    pub filter: UsageFilter,
    pub page_token: Option<String>,
}

impl UsageParams {
    pub fn new() -> Self {
        Self {
            max_results: Some(500),
            frequency: None,
            group_by: None,
            filter: UsageFilter::default(),
            page_token: None,
        }
    }

    /// Query-string pairs as produced by Python's custom `Params.model_dump()`.
    pub fn to_query_pairs(&self) -> Vec<(String, String)> {
        let mut pairs = Vec::new();
        if let Some(m) = self.max_results {
            pairs.push(("maxResults".to_string(), m.to_string()));
        }
        if let Some(f) = &self.frequency {
            if !f.is_empty() {
                pairs.push(("frequency".to_string(), f.clone()));
            }
        }
        if let Some(g) = self.group_by {
            pairs.push(("groupBy".to_string(), g.as_str().to_string()));
        }
        let filter_str = self.filter.to_filter_string();
        if !filter_str.is_empty() {
            pairs.push(("filter".to_string(), filter_str));
        }
        if let Some(t) = &self.page_token {
            if !t.is_empty() {
                pairs.push(("pageToken".to_string(), t.clone()));
            }
        }
        pairs
    }

    pub fn for_usage(&self, id: &str, start_time: i64, end_time: i64) -> UsageParams {
        let mut p = self.clone();
        p.filter.start_time = Some(start_time);
        p.filter.end_time = Some(end_time);
        p.filter.project_id = Some(id.to_string());
        p
    }
}

#[derive(Debug, Clone)]
pub struct UsageData {
    pub id: String,
    pub r#type: String,
    pub start: Value,
    pub end: Value,
    pub usage: f64,
}

impl UsageData {
    fn from_json(v: &Value) -> Option<UsageData> {
        let obj = v.as_object()?;
        let id = obj.get("id")?.as_str()?.to_string();
        let r#type = obj.get("type")?.as_str()?.to_string();
        let start = obj.get("startTime").cloned().unwrap_or(Value::Null);
        let end = obj.get("endTime").cloned().unwrap_or(Value::Null);
        let usage = obj.get("usage").and_then(|u| u.as_f64()).unwrap_or(0.0);
        Some(UsageData {
            id,
            r#type,
            start,
            end,
            usage,
        })
    }
}

/// Parse a usage timestamp into unix milliseconds (Python `datetime.timestamp() * 1000`).
pub fn timestamp_millis(value: &Value) -> i64 {
    let Some(s) = value.as_str() else {
        return 0;
    };
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
        return dt.timestamp_millis();
    }
    if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f") {
        return dt.and_utc().timestamp_millis();
    }
    if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S") {
        return dt.and_utc().timestamp_millis();
    }
    0
}

fn usage_record_map(u: &UsageData) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("id".into(), Value::String(u.id.clone()));
    m.insert("type".into(), Value::String(u.r#type.clone()));
    m.insert("start".into(), u.start.clone());
    m.insert("end".into(), u.end.clone());
    m.insert("usage".into(), json!(u.usage));
    m
}

/// One logical `get_usage` call with pagination.
pub async fn get_usage_raw(
    settings: &Settings,
    params: &UsageParams,
    nonzero: bool,
) -> Result<Vec<UsageData>, ApiError> {
    let mut results: Vec<UsageData> = Vec::new();
    let mut current = params.clone();
    loop {
        let pairs = current.to_query_pairs();
        let value = get_json(settings, "/v0/usage", &pairs).await?;
        let data = value
            .get("data")
            .and_then(|d| d.as_array())
            .cloned()
            .unwrap_or_default();
        for item in &data {
            if let Some(u) = UsageData::from_json(item) {
                if !nonzero || u.usage > 0.0 {
                    results.push(u);
                }
            }
        }
        let next = value
            .get("nextPageToken")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());
        match next {
            Some(token) => current.page_token = Some(token),
            None => break,
        }
    }
    Ok(results)
}

/// `get_usage(uri, pat, params=Params(), use_df=True)` -> records.
pub async fn get_usage_df(
    settings: &Settings,
    params: Option<&UsageParams>,
    nonzero: bool,
    add_project_id: bool,
) -> Result<Vec<Map<String, Value>>, ApiError> {
    let defaults = UsageParams::new();
    let params = params.unwrap_or(&defaults);
    let data = get_usage_raw(settings, params, nonzero).await?;
    let project_id = if add_project_id {
        params.filter.project_id.clone()
    } else {
        None
    };
    Ok(data
        .iter()
        .map(|u| {
            let mut m = usage_record_map(u);
            if let Some(pid) = &project_id {
                m.insert("project_id".into(), Value::String(pid.clone()));
            }
            m
        })
        .collect())
}

/// `get_usage(..., usages=[...], params=Params(groupBy=ENGINE), use_df=True, add_project_id=True)`.
async fn get_engine_usage_for_usages(
    settings: &Settings,
    base_params: &UsageParams,
    usages: &[UsageData],
) -> Vec<Map<String, Value>> {
    let results = join_all(usages.iter().map(|u| {
        let params = base_params.for_usage(
            &u.id,
            timestamp_millis(&u.start),
            timestamp_millis(&u.end),
        );
        let settings_ref = settings;
        async move { get_usage_df(settings_ref, Some(&params), true, true).await }
    }))
    .await;
    let mut out = Vec::new();
    for r in results {
        if let Ok(rows) = r {
            out.extend(rows);
        }
    }
    out
}

/// Returns `(engines_per_project, projects_usage, engines_usage)`.
/// Note BuildUsageReport uses the last two; `engines_per_project` is kept for
/// parity with the Python helper.
pub async fn get_consolidated_usage(
    settings: &Settings,
) -> Result<
    (
        Vec<Map<String, Value>>,
        Vec<Map<String, Value>>,
        Vec<Map<String, Value>>,
    ),
    ApiError,
> {
    let (engines_per_project, projects_usage) = tokio::join!(
        get_engines_per_project(settings),
        get_usage_df(settings, None, true, false)
    );
    let engines_per_project = engines_per_project?;
    let mut projects_usage = projects_usage?;

    // Build UsageData list from project usage rows (before renaming id -> project_id).
    let usages: Vec<UsageData> = projects_usage
        .iter()
        .filter_map(|row| {
            let id = row.get("id")?.as_str()?.to_string();
            let r#type = row.get("type")?.as_str()?.to_string();
            Some(UsageData {
                id,
                r#type,
                start: row.get("start").cloned().unwrap_or(Value::Null),
                end: row.get("end").cloned().unwrap_or(Value::Null),
                usage: row.get("usage").and_then(|v| v.as_f64()).unwrap_or(0.0),
            })
        })
        .collect();

    let mut engine_params = UsageParams::new();
    engine_params.group_by = Some(UsageType::Engine);
    let engines_usage = get_engine_usage_for_usages(settings, &engine_params, &usages).await;

    // Rename columns.
    for row in projects_usage.iter_mut() {
        if let Some(v) = row.remove("id") {
            row.insert("project_id".into(), v);
        }
    }
    let engines_usage: Vec<Map<String, Value>> = engines_usage
        .into_iter()
        .map(|mut row| {
            if let Some(v) = row.remove("id") {
                row.insert("engine_id".into(), v);
            }
            row
        })
        .collect();

    Ok((engines_per_project, projects_usage, engines_usage))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_serialization_matches_python() {
        let mut p = UsageParams::new();
        p.group_by = Some(UsageType::Engine);
        p.filter.start_time = Some(1000);
        p.filter.end_time = Some(2000);
        let pairs = p.to_query_pairs();
        assert!(pairs.contains(&("maxResults".into(), "500".into())));
        assert!(pairs.contains(&("groupBy".into(), "ENGINE".into())));
        assert!(pairs.contains(&("filter".into(), "start_time >= 1000 && start_time <= 2000".into())));
    }

    #[test]
    fn usage_record_field_names() {
        let u = UsageData {
            id: "p1".into(),
            r#type: "PROJECT".into(),
            start: json!("2026-01-01T00:00:00Z"),
            end: json!("2026-01-02T00:00:00Z"),
            usage: 1.5,
        };
        let m = usage_record_map(&u);
        let keys: Vec<&String> = m.keys().collect();
        assert_eq!(keys, vec!["id", "type", "start", "end", "usage"]);
    }
}
