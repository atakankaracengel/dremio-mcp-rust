// Ported from dremio/dremio-mcp (https://github.com/dremio/dremio-mcp),
// Copyright 2025 Dremio Corporation, licensed under the Apache License, Version 2.0.
// Modified and re-implemented in Rust; see LICENSE and NOTICE.

use crate::api::dremio::{endpoint_v3, get_json, post_json};
use crate::api::transport::ApiError;
use crate::settings::Settings;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Query {
    pub sql: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<Vec<String>>,
    #[serde(rename = "engineName", default, skip_serializing_if = "Option::is_none")]
    pub engine_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub references: Option<Map<String, Value>>,
}

impl Query {
    pub fn new(sql: impl Into<String>) -> Self {
        Self {
            sql: sql.into(),
            context: None,
            engine_name: None,
            references: None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct QueryResult {
    pub rows: Vec<Map<String, Value>>,
    pub total_rows: usize,
    pub returned_rows: usize,
    pub pages_fetched: usize,
    pub result_schema: Option<Vec<ResultSchema>>,
}

impl QueryResult {
    pub fn truncated(&self) -> bool {
        self.returned_rows < self.total_rows
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ResultSchemaType {
    pub name: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ResultSchema {
    pub name: String,
    #[serde(rename = "type")]
    pub r#type: ResultSchemaType,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JobResults {
    #[serde(default)]
    #[allow(dead_code)]
    row_count: usize,
    #[serde(default)]
    schema: Option<Vec<ResultSchema>>,
    #[serde(default)]
    rows: Vec<Map<String, Value>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Job {
    #[serde(default)]
    job_state: String,
    #[serde(default)]
    row_count: Option<i64>,
    #[serde(default)]
    error_message: Option<String>,
    #[serde(default)]
    cancellation_reason: Option<String>,
}

impl Job {
    fn done(&self) -> bool {
        matches!(self.job_state.as_str(), "COMPLETED" | "CANCELED" | "FAILED")
    }
    fn succeeded(&self) -> bool {
        self.job_state == "COMPLETED"
    }
}

fn parse_job(value: &Value) -> Result<Job, ApiError> {
    serde_json::from_value(value.clone())
        .map_err(|e| ApiError::Deserialization(format!("Unable to parse job response: {e}")))
}

fn parse_job_results(value: &Value) -> Result<JobResults, ApiError> {
    serde_json::from_value(value.clone())
        .map_err(|e| ApiError::Deserialization(format!("Unable to parse job results: {e}")))
}

async fn fetch_results(
    settings: &Settings,
    project_id: Option<&str>,
    job_id: &str,
    offset: usize,
    limit: usize,
) -> Result<JobResults, ApiError> {
    let endpoint = match project_id {
        Some(pid) if !pid.is_empty() => format!("/v0/projects/{pid}"),
        _ => "/api/v3".to_string(),
    };
    let params = vec![
        ("offset".to_string(), offset.to_string()),
        ("limit".to_string(), limit.to_string()),
    ];
    let value = get_json(settings, &format!("{endpoint}/job/{job_id}/results"), &params).await?;
    parse_job_results(&value)
}

/// Ask Dremio to cancel a job (best effort; failures are only logged).
async fn cancel_job(settings: &Settings, endpoint: &str, job_id: &str) {
    let url = format!("{endpoint}/job/{job_id}/cancel");
    match post_json(settings, &url, None, &[]).await {
        Ok(_) => tracing::warn!("Job {job_id} cancelled after exceeding the timeout"),
        Err(e) => tracing::warn!("Failed to cancel timed-out job {job_id}: {e}"),
    }
}

async fn wait_for_job(settings: &Settings, endpoint: &str, job_id: &str) -> Result<Job, ApiError> {
    let dremio = settings.dremio.as_ref();
    let delay = dremio.map(|d| d.polling_interval()).unwrap_or(1.0);
    let timeout_secs = dremio.map(|d| d.job_timeout_secs()).unwrap_or(600.0);
    let deadline = if timeout_secs > 0.0 {
        Some(tokio::time::Instant::now() + Duration::from_secs_f64(timeout_secs))
    } else {
        None
    };
    let mut job = parse_job(&get_json(settings, &format!("{endpoint}/job/{job_id}"), &[]).await?)?;
    while !job.done() {
        match deadline {
            Some(deadline) => {
                let now = tokio::time::Instant::now();
                if now >= deadline {
                    cancel_job(settings, endpoint, job_id).await;
                    return Err(ApiError::Transport(format!(
                        "Job {job_id} timed out after {timeout_secs}s and was cancelled"
                    )));
                }
                let sleep = Duration::from_secs_f64(delay.max(0.0)).min(deadline - now);
                tokio::time::sleep(sleep).await;
            }
            None => {
                tokio::time::sleep(Duration::from_secs_f64(delay.max(0.0))).await;
            }
        }
        job = parse_job(&get_json(settings, &format!("{endpoint}/job/{job_id}"), &[]).await?)?;
    }
    if !job.succeeded() {
        let emsg = match job.error_message.filter(|s| !s.is_empty()) {
            Some(m) => m,
            None if job.job_state == "CANCELED" => job
                .cancellation_reason
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "Unknown error".to_string()),
            None => "Unknown error".to_string(),
        };
        return Err(ApiError::Transport(format!("Job {job_id} failed: {emsg}")));
    }
    Ok(job)
}

fn approx_row_bytes(row: &Map<String, Value>) -> usize {
    serde_json::to_string(row).map(|s| s.len()).unwrap_or(0)
}

/// Run `query` with the same guardrails as Python's `_run_query_result`:
/// stop fetching result pages once the rows read so far exceed `max_bytes`.
pub async fn run_query_result(
    settings: &Settings,
    query: &Query,
    max_bytes: Option<i64>,
) -> Result<QueryResult, ApiError> {
    let dremio = settings.dremio.as_ref();
    let project_id = dremio.and_then(|d| d.project_id());
    let endpoint = endpoint_v3(settings);
    let mut body = serde_json::to_value(query).unwrap_or_else(|_| json!({}));
    if let Some(obj) = body.as_object_mut() {
        obj.retain(|_, v| !v.is_null());
        if !obj.contains_key("engineName") {
            if let Some(engine_name) = dremio.and_then(|d| d.engine_name()) {
                obj.insert("engineName".into(), Value::String(engine_name));
            }
        }
    }
    let submission = post_json(settings, &format!("{endpoint}/sql"), Some(&body), &[]).await?;
    let job_id = submission
        .get("id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| ApiError::Deserialization(format!("Missing job id in response: {submission}")))?
        .to_string();

    let job = wait_for_job(settings, &endpoint, &job_id).await?;
    let total_rows = job.row_count.unwrap_or(0).max(0) as usize;
    if total_rows == 0 {
        return Ok(QueryResult::default());
    }

    let max_bytes = max_bytes.unwrap_or(0);
    let fetch_rows = total_rows;
    let page_size = 500.min(fetch_rows);
    let mut rows: Vec<Map<String, Value>> = Vec::new();
    let mut result_schema: Option<Vec<ResultSchema>> = None;
    let mut pages_fetched = 0usize;
    let mut fetched_bytes: usize = 0;
    let mut off = 0usize;
    while off < fetch_rows {
        let remaining = fetch_rows - rows.len();
        if remaining == 0 {
            break;
        }
        let page_limit = page_size.min(remaining);
        let page = fetch_results(settings, project_id.as_deref(), &job_id, off, page_limit).await?;
        pages_fetched += 1;
        if result_schema.is_none() {
            result_schema = page.schema.clone();
        }
        if page.rows.is_empty() {
            break;
        }
        let take = page.rows.len().min(remaining);
        let page_rows: Vec<Map<String, Value>> = page.rows.into_iter().take(take).collect();
        if max_bytes > 0 {
            fetched_bytes += page_rows.iter().map(approx_row_bytes).sum::<usize>();
        }
        rows.extend(page_rows);
        if rows.len() >= fetch_rows {
            break;
        }
        if max_bytes > 0 && fetched_bytes > max_bytes as usize {
            break;
        }
        off += page_size;
    }

    let returned_rows = rows.len();
    Ok(QueryResult {
        rows,
        total_rows,
        returned_rows,
        pages_fetched,
        result_schema,
    })
}

/// Convenience wrapper: run a SQL string as a `Query` with the configured
/// `max_result_bytes` guardrail.
pub async fn run_query(settings: &Settings, sql: &str) -> Result<QueryResult, ApiError> {
    let max_bytes = settings.dremio.as_ref().map(|d| d.max_result_bytes());
    run_query_result(settings, &Query::new(sql), max_bytes).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn test_settings(uri: &str) -> Settings {
        let yaml = format!(
            "dremio:\n  uri: {uri}\n  pat: test-pat\n  api:\n    polling_interval: 0.01\n  max_result_bytes: 204800\n"
        );
        crate::settings::settings_from_sources(Some(&yaml), &Default::default()).unwrap()
    }

    #[tokio::test]
    async fn runs_query_and_fetches_pages() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v3/sql"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "job-1"})))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v3/job/job-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "jobState": "COMPLETED",
                "rowCount": 3,
                "queryType": "REST"
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v3/job/job-1/results"))
            .and(query_param("offset", "0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "rowCount": 3,
                "schema": [{"name": "a", "type": {"name": "INTEGER"}}],
                "rows": [{"a": 1}, {"a": 2}, {"a": 3}]
            })))
            .mount(&server)
            .await;

        let settings = test_settings(&server.uri());
        let result = run_query(&settings, "SELECT 1").await.unwrap();
        assert_eq!(result.total_rows, 3);
        assert_eq!(result.returned_rows, 3);
        assert_eq!(result.pages_fetched, 1);
        assert_eq!(result.rows[2]["a"], 3);
    }

    #[tokio::test]
    async fn surfaces_job_failure() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v3/sql"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "job-2"})))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v3/job/job-2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "jobState": "FAILED",
                "errorMessage": "syntax error",
                "queryType": "REST"
            })))
            .mount(&server)
            .await;

        let settings = test_settings(&server.uri());
        let err = run_query(&settings, "SELEC 1").await.unwrap_err();
        assert!(err.to_string().contains("Job job-2 failed: syntax error"));
    }
}
