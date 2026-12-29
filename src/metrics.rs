// Ported from dremio/dremio-mcp (https://github.com/dremio/dremio-mcp),
// Copyright 2025 Dremio Corporation, licensed under the Apache License, Version 2.0.
// Modified and re-implemented in Rust; see LICENSE and NOTICE.

use prometheus::{
    Encoder, HistogramOpts, HistogramVec, IntCounterVec, Opts, Registry, TextEncoder,
};
use std::sync::OnceLock;

pub struct Metrics {
    pub registry: Registry,
    pub invocation_counter: IntCounterVec,
    pub invocation_duration: HistogramVec,
    pub tool_response_bytes: HistogramVec,
    pub tool_result_errors: IntCounterVec,
    pub sql_result_total_rows: HistogramVec,
    pub sql_result_returned_rows: HistogramVec,
    pub sql_result_response_bytes: HistogramVec,
    pub sql_result_pages_fetched: HistogramVec,
    pub sql_result_truncations: IntCounterVec,
}

static METRICS: OnceLock<Metrics> = OnceLock::new();

pub fn metrics() -> &'static Metrics {
    METRICS.get_or_init(|| {
        let registry = Registry::new();
        let counter = |name: &str, help: &str, labels: &[&str]| {
            let c = IntCounterVec::new(Opts::new(name, help), labels).unwrap();
            registry.register(Box::new(c.clone())).unwrap();
            c
        };
        let histogram = |name: &str, help: &str, labels: &[&str]| {
            let h = HistogramVec::new(HistogramOpts::new(name, help), labels).unwrap();
            registry.register(Box::new(h.clone())).unwrap();
            h
        };
        Metrics {
            // Counter names include the `_total` suffix to match the exposition
            // of the Python client (`prometheus_client`) used by the original.
            invocation_counter: counter(
                "mcp_tool_invocations_total",
                "Number of times a tool is invoked",
                &["tool", "project_id"],
            ),
            invocation_duration: histogram(
                "mcp_tool_invocation_duration",
                "Time taken to invoke a tool",
                &["tool", "project_id"],
            ),
            tool_response_bytes: histogram(
                "mcp_tool_response_bytes",
                "UTF-8 serialized response payload bytes returned by a tool invocation",
                &["tool", "project_id"],
            ),
            tool_result_errors: counter(
                "mcp_tool_result_errors_total",
                "Number of tool invocations that returned or raised an error",
                &["tool", "project_id"],
            ),
            sql_result_total_rows: histogram(
                "mcp_runsql_total_rows",
                "Total row count reported by Dremio jobs invoked via RunSqlQuery",
                &["project_id"],
            ),
            sql_result_returned_rows: histogram(
                "mcp_runsql_returned_rows",
                "Number of rows returned to the MCP client by RunSqlQuery after truncation",
                &["project_id"],
            ),
            sql_result_response_bytes: histogram(
                "mcp_runsql_response_bytes",
                "UTF-8 JSON response payload bytes returned by RunSqlQuery",
                &["project_id"],
            ),
            sql_result_pages_fetched: histogram(
                "mcp_runsql_pages_fetched",
                "Number of result pages fetched from Dremio for each RunSqlQuery invocation",
                &["project_id"],
            ),
            sql_result_truncations: counter(
                "mcp_runsql_truncations_total",
                "Number of RunSqlQuery responses truncated by server-side guards",
                &["project_id", "reason"],
            ),
            registry,
        }
    })
}

pub fn gather_text() -> String {
    let m = metrics();
    let metric_families = m.registry.gather();
    let encoder = TextEncoder::new();
    let mut buffer = Vec::new();
    if let Err(e) = encoder.encode(&metric_families, &mut buffer) {
        tracing::warn!("Unable to encode metrics: {e}");
    }
    String::from_utf8(buffer).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exports_metric_names_like_python_client() {
        let m = metrics();
        m.invocation_counter
            .with_label_values(&["RunSqlQuery", "None"])
            .inc();
        m.invocation_duration
            .with_label_values(&["RunSqlQuery", "None"])
            .observe(0.1);
        m.sql_result_total_rows.with_label_values(&["None"]).observe(2.0);
        m.sql_result_truncations
            .with_label_values(&["None", "byte_limit"])
            .inc();
        m.tool_result_errors
            .with_label_values(&["RunSqlQuery", "None"])
            .inc();
        let text = gather_text();
        assert!(
            text.contains("mcp_tool_invocations_total{project_id=\"None\",tool=\"RunSqlQuery\"}"),
            "unexpected metrics exposition:\n{text}"
        );
        assert!(text.contains("mcp_tool_invocation_duration_bucket"));
        assert!(text.contains("mcp_tool_result_errors_total"));
        assert!(text.contains("mcp_runsql_total_rows_count"));
        assert!(text.contains("mcp_runsql_truncations_total"));
    }
}

/// Serve the Prometheus metrics on `host:port`.
pub async fn serve_metrics(
    host: String,
    port: u16,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    let app = axum::Router::new().route(
        "/",
        axum::routing::get(|| async {
            (
                [(http::header::CONTENT_TYPE, "text/plain; version=0.0.4; charset=utf-8")],
                gather_text(),
            )
        }),
    )
    .route(
        "/metrics",
        axum::routing::get(|| async {
            (
                [(http::header::CONTENT_TYPE, "text/plain; version=0.0.4; charset=utf-8")],
                gather_text(),
            )
        }),
    );
    let addr = format!("{host}:{port}");
    match tokio::net::TcpListener::bind(&addr).await {
        Ok(listener) => {
            tracing::info!("Metrics server listening on {addr}");
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = shutdown.changed().await;
                })
                .await;
        }
        Err(e) => tracing::error!("Unable to bind metrics server on {addr}: {e}"),
    }
}
