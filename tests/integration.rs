use dremio_mcp_rust::settings::{settings_from_sources, Settings};
use dremio_mcp_rust::tools;
use serde_json::{json, Map, Value};
use wiremock::matchers::{body_partial_json, header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn args(value: Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap_or_default()
}

fn dremio_settings(uri: &str, extra_yaml: &str) -> Settings {
    let yaml = format!(
        "dremio:\n  uri: {uri}\n  pat: test-pat\n  api:\n    polling_interval: 0.01\n    http_retry:\n      max_retries: 3\n      initial_delay: 0.01\n      max_delay: 0.05\n      backoff_multiplier: 2.0\n{extra_yaml}\n"
    );
    settings_from_sources(Some(&yaml), &Default::default()).unwrap()
}

#[tokio::test]
async fn run_sql_query_end_to_end() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v3/sql"))
        .and(header("authorization", "Bearer test-pat"))
        .and(body_partial_json(json!({
            "sql": "/* dremioai: submitter=RunSqlQuery */\nSELECT * FROM t"
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "job-1"})))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v3/job/job-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "jobState": "COMPLETED", "rowCount": 2, "queryType": "REST"
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v3/job/job-1/results"))
        .and(query_param("offset", "0"))
        .and(query_param("limit", "2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "rowCount": 2,
            "schema": [{"name": "a", "type": {"name": "INTEGER"}}],
            "rows": [{"a": 1}, {"a": 2}]
        })))
        .mount(&server)
        .await;

    let s = dremio_settings(&server.uri(), "");
    let outcome = tools::call_tool(&s, "RunSqlQuery", &args(json!({"query": "SELECT * FROM t"}))).await;
    assert!(!outcome.is_error, "{}", outcome.text);
    assert_eq!(outcome.text, r#"{"result":[{"a":1},{"a":2}]}"#);
}

#[tokio::test]
async fn run_sql_query_rejects_dml() {
    let server = MockServer::start().await;
    let s = dremio_settings(&server.uri(), "");
    let outcome = tools::call_tool(&s, "RunSqlQuery", &args(json!({"query": "DROP TABLE t"}))).await;
    assert!(outcome.is_error);
    assert!(outcome.text.contains("Only SELECT queries are allowed"));
}

#[tokio::test]
async fn run_sql_query_times_out_and_cancels_job() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v3/sql"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "job-slow"})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v3/job/job-slow"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "jobState": "RUNNING", "queryType": "REST"
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/v3/job/job-slow/cancel"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "job-slow"})))
        .expect(1)
        .mount(&server)
        .await;

    let yaml = format!(
        "dremio:\n  uri: {}\n  pat: test-pat\n  api:\n    polling_interval: 0.01\n    job_timeout_secs: 0.08\n",
        server.uri()
    );
    let s = settings_from_sources(Some(&yaml), &Default::default()).unwrap();
    let started = std::time::Instant::now();
    let outcome = tools::call_tool(&s, "RunSqlQuery", &args(json!({"query": "SELECT slow"}))).await;
    assert!(outcome.is_error);
    assert!(outcome.text.contains("timed out after"), "{}", outcome.text);
    assert!(outcome.text.contains("was cancelled"), "{}", outcome.text);
    assert!(started.elapsed().as_secs_f64() < 2.0, "timeout took too long");
    let reqs = server.received_requests().await.unwrap();
    assert!(
        reqs.iter().any(|r| r.method == wiremock::http::Method::POST
            && r.url.path() == "/api/v3/job/job-slow/cancel"),
        "cancel endpoint was not called"
    );
}

#[tokio::test]
async fn cloud_job_timeout_uses_project_endpoint_for_cancel() {
    let server = MockServer::start().await;
    let project = "11111111-2222-3333-4444-555555555555";
    Mock::given(method("POST"))
        .and(path(format!("/v0/projects/{project}/sql")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "job-cloud-slow"})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/v0/projects/{project}/job/job-cloud-slow")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "jobState": "RUNNING", "queryType": "REST"
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("/v0/projects/{project}/job/job-cloud-slow/cancel")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "job-cloud-slow"})))
        .expect(1)
        .mount(&server)
        .await;
    let yaml = format!(
        "dremio:\n  uri: {}\n  pat: test-pat\n  project_id: {project}\n  api:\n    polling_interval: 0.01\n    job_timeout_secs: 0.08\n",
        server.uri()
    );
    let s = settings_from_sources(Some(&yaml), &Default::default()).unwrap();
    let outcome = tools::call_tool(&s, "RunSqlQuery", &args(json!({"query": "SELECT slow"}))).await;
    assert!(outcome.is_error);
    assert!(outcome.text.contains("timed out after"), "{}", outcome.text);
}

#[tokio::test]
async fn run_sql_query_rejects_unparseable_sql() {
    let s = dremio_settings("http://127.0.0.1:9", "");
    let outcome = tools::call_tool(&s, "RunSqlQuery", &args(json!({"query": "SELECT FROM WHERE %%%"}))).await;
    assert!(outcome.is_error);
    assert!(outcome.text.contains("Only SELECT queries are allowed"));
}

#[tokio::test]
async fn run_sql_query_surfaces_job_failure() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v3/sql"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "job-bad"})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v3/job/job-bad"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "jobState": "FAILED", "errorMessage": "boom", "queryType": "REST"
        })))
        .mount(&server)
        .await;
    let s = dremio_settings(&server.uri(), "");
    let outcome = tools::call_tool(&s, "RunSqlQuery", &args(json!({"query": "SELECT broken"}))).await;
    assert!(outcome.is_error);
    assert!(outcome.text.contains("Job job-bad failed: boom"));
    assert!(outcome.text.contains("The query failed. Please check the syntax and try again"));
}

#[tokio::test]
async fn run_sql_query_truncates_by_byte_budget() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v3/sql"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "job-big"})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v3/job/job-big"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "jobState": "COMPLETED", "rowCount": 100, "queryType": "REST"
        })))
        .mount(&server)
        .await;
    let rows: Vec<Value> = (0..100).map(|i| json!({"col": format!("value-{i:04}")})).collect();
    let page1: Vec<Value> = rows[..50].to_vec();
    Mock::given(method("GET"))
        .and(path("/api/v3/job/job-big/results"))
        .and(query_param("offset", "0"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "rowCount": 100,
            "schema": [{"name": "col", "type": {"name": "VARCHAR"}}],
            "rows": page1
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v3/job/job-big/results"))
        .and(query_param("offset", "50"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "rowCount": 100,
            "schema": [{"name": "col", "type": {"name": "VARCHAR"}}],
            "rows": &rows[50..]
        })))
        .mount(&server)
        .await;

    let s = dremio_settings(&server.uri(), "  max_result_bytes: 600\n");
    let outcome = tools::call_tool(&s, "RunSqlQuery", &args(json!({"query": "SELECT col FROM big"}))).await;
    assert!(!outcome.is_error, "{}", outcome.text);
    let parsed: Value = serde_json::from_str(&outcome.text).unwrap();
    assert_eq!(parsed["truncated"], true);
    assert_eq!(parsed["total_rows"], 100);
    assert_eq!(parsed["truncation_reason"], "byte_limit");
    let returned = parsed["result"].as_array().unwrap().len();
    assert!(returned < 100 && returned > 0);
    assert_eq!(parsed["returned_rows"], returned);
    assert!(outcome.text.len() <= 600);
}

#[tokio::test]
async fn get_schema_includes_tags_and_strips_sql() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v3/catalog/by-path/Samples/s/t"))
        .and(query_param("removeCatalogName", "true"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "ds-1",
            "name": "t",
            "path": ["Samples", "s", "t"],
            "sql": "SELECT 1",
            "fields": [{"name": "a", "type": {"name": "INTEGER"}}]
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v3/catalog/ds-1/collaboration/tag"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"tags": ["tag1"]})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v3/catalog/ds-1/collaboration/wiki"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"text": "my wiki"})))
        .mount(&server)
        .await;

    let s = dremio_settings(&server.uri(), "");
    let outcome = tools::call_tool(
        &s,
        "GetSchemaOfTable",
        &args(json!({"table_name": "\"Samples\".\"s\".\"t\""})),
    )
    .await;
    assert!(!outcome.is_error, "{}", outcome.text);
    let parsed: Value = serde_json::from_str(&outcome.text).unwrap();
    assert!(parsed.get("sql").is_none());
    assert_eq!(parsed["tags"], json!(["tag1"]));
    assert_eq!(parsed["description"], json!("my wiki"));
    assert_eq!(parsed["fields"][0]["name"], "a");

    // Empty input returns a validation error dict (not a tool error).
    let empty = tools::call_tool(&s, "GetSchemaOfTable", &args(json!({"table_name": ""}))).await;
    assert!(!empty.is_error);
    assert!(empty.text.contains("table_name must not be empty"));
}

#[tokio::test]
async fn lineage_maps_404_to_friendly_message() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v3/catalog/by-path/Samples/s/t"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "ds-1", "name": "t", "path": ["Samples", "s", "t"]
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v3/catalog/ds-1/lineage"))
        .and(query_param("removeCatalogName", "true"))
        .respond_with(ResponseTemplate::new(404).set_body_string("not found"))
        .mount(&server)
        .await;
    let s = dremio_settings(&server.uri(), "");
    let outcome = tools::call_tool(
        &s,
        "GetTableOrViewLineage",
        &args(json!({"table_name": "\"Samples\".\"s\".\"t\""})),
    )
    .await;
    let parsed: Value = serde_json::from_str(&outcome.text).unwrap();
    assert_eq!(parsed["error"], "Unable to retrieve lineage for the specified table or view.");
    assert_eq!(
        parsed["message"],
        "The table or view was not found. Please verify the table name and try again."
    );

    // Successful lineage returns camelCase edges.
    let server2 = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v3/catalog/ds-9/lineage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "entities": [{"id": "ds-9", "name": "t", "path": ["Samples", "s", "t"], "type": "DATASET"}],
            "sourceEdges": [{"upstream": {"entityId": "src"}, "downstream": {"entityId": "ds-9"}}],
            "datasetEdges": []
        })))
        .mount(&server2)
        .await;
    let s2 = dremio_settings(&server2.uri(), "");
    let ok = tools::call_tool(&s2, "GetTableOrViewLineage", &args(json!({"table_name": "ds-9"}))).await;
    let parsed_ok: Value = serde_json::from_str(&ok.text).unwrap();
    assert_eq!(parsed_ok["sourceEdges"][0]["upstream"]["entityId"], "src");
    assert_eq!(parsed_ok["entities"][0]["type"], "DATASET");
}

#[tokio::test]
async fn search_tables_and_views_returns_rows_with_schema() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v3/search"))
        .and(query_param("removeCatalogName", "true"))
        .and(body_partial_json(json!({"filter": "category in [\"TABLE\"]", "query": "orders"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "sessionId": "s1",
            "results": [{
                "category": "TABLE",
                "catalogObject": {
                    "path": ["Samples", "s", "orders"],
                    "labels": ["a", "b"],
                    "wiki": "Orders table",
                    "type": "TABLE"
                }
            }]
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/v3/search"))
        .and(body_partial_json(json!({"filter": "category in [\"VIEW\"]"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": []})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v3/catalog/by-path/Samples/s/orders"))
        .and(query_param("removeCatalogName", "true"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "ds-2",
            "name": "orders",
            "path": ["Samples", "s", "orders"],
            "fields": [{"name": "id", "type": {"name": "BIGINT"}}]
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v3/catalog/ds-2/collaboration/tag"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"tags": ["a", "b"]})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v3/catalog/ds-2/collaboration/wiki"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"text": "Orders table"})))
        .mount(&server)
        .await;

    let s = dremio_settings(&server.uri(), "  enable_search: true\n  enable_remote_tools: false\n");
    let outcome = tools::call_tool(
        &s,
        "SearchTableAndViews",
        &args(json!({"query": "orders", "topN": 5})),
    )
    .await;
    assert!(!outcome.is_error, "{}", outcome.text);
    let parsed: Value = serde_json::from_str(&outcome.text).unwrap();
    let rows = parsed["results"]["tables_and_views"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["name"], "\"Samples\".\"s\".\"orders\"");
    assert_eq!(rows[0]["tags"], "a,b");
    assert_eq!(rows[0]["description"], "Orders table");
    assert_eq!(rows[0]["not_found"], false);
    assert_eq!(rows[0]["schema"]["id"], "BIGINT");
    // topN == server limit (10) is fine; topN 5 < 10 â†’ no NOTE, topN 50 â†’ NOTE
    assert!(parsed["results"].get("NOTE").is_none());

    let capped = tools::call_tool(
        &s,
        "SearchTableAndViews",
        &args(json!({"query": "orders", "topN": 50})),
    )
    .await;
    let parsed_capped: Value = serde_json::from_str(&capped.text).unwrap();
    assert_eq!(
        parsed_capped["results"]["NOTE"],
        "Search results truncated and capped to 10"
    );
}

#[tokio::test]
async fn dynamic_remote_tools_discover_and_call() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v4/ai/tools"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "tools": [{"name": "JavaTool1", "description": "A tool from Java", "inputSchema": {"type": "object"}}]
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/v4/ai/tools/RemoteEcho:invoke"))
        .and(body_partial_json(json!({"args": {"msg": "hello"}})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": {"value": "hello"}
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/v4/ai/tools/Broken:invoke"))
        .respond_with(ResponseTemplate::new(500).set_body_string("kaboom"))
        .mount(&server)
        .await;

    let s = dremio_settings(&server.uri(), "  enable_remote_tools: true\n");
    let discovered = tools::call_tool(&s, "DiscoverDynamicTools", &args(json!({}))).await;
    let parsed: Value = serde_json::from_str(&discovered.text).unwrap();
    assert_eq!(parsed["tools"][0]["name"], "JavaTool1");
    assert_eq!(parsed["tools"][0]["input_schema"]["type"], "object");

    let called = tools::call_tool(
        &s,
        "CallDynamicTool",
        &args(json!({"tool_name": "RemoteEcho", "tool_arguments": "{\"msg\":\"hello\"}"})),
    )
    .await;
    assert_eq!(called.text, r#"{"result":{"value":"hello"}}"#);

    let broken = tools::call_tool(
        &s,
        "CallDynamicTool",
        &args(json!({"tool_name": "Broken", "tool_arguments": "{}"})),
    )
    .await;
    let parsed_broken: Value = serde_json::from_str(&broken.text).unwrap();
    assert!(parsed_broken["error"].as_str().unwrap().contains("500"));

    let invalid = tools::call_tool(
        &s,
        "CallDynamicTool",
        &args(json!({"tool_name": "X", "tool_arguments": "not valid json {{{"})),
    )
    .await;
    assert!(invalid.text.starts_with("Invalid JSON in tool_arguments:"));

    let disabled = dremio_settings(&server.uri(), "  enable_remote_tools: false\n");
    let off = tools::call_tool(&disabled, "DiscoverDynamicTools", &args(json!({}))).await;
    assert_eq!(off.text, "Remote tools are not enabled.");
}

#[tokio::test]
async fn promql_query_returns_records() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query_range"))
        .and(query_param("query", "jobs_total"))
        .and(query_param("start", "-7d"))
        .and(query_param("step", "1h"))
        .and(header("authorization", "Bearer prom-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "status": "success",
            "data": {
                "resultType": "matrix",
                "result": [{
                    "metric": {"__name__": "jobs_total", "engine": "prod"},
                    "values": [[1767225600, "1.5"], [1767229200, "2"]]
                }]
            }
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query_range"))
        .and(query_param("query", "jobs_total"))
        .and(query_param("start", "-30m"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "status": "success",
            "data": {
                "resultType": "vector",
                "result": [{"metric": {"__name__": "jobs_total", "engine": "prod"}, "value": [1767225600, "3"]}]
            }
        })))
        .mount(&server)
        .await;

    let yaml_extra = format!("prometheus:\n  uri: {}\n  token: prom-token\n", server.uri());
    let s = dremio_settings(&server.uri(), &yaml_extra);
    let outcome = tools::call_tool(&s, "RunPromQL", &args(json!({"promql_query": "jobs_total"}))).await;
    assert!(!outcome.is_error, "{}", outcome.text);
    // Python/FastMCP converts a list result into one text block per record.
    let blocks = outcome.blocks.as_ref().unwrap();
    let rows: Vec<Value> = blocks
        .iter()
        .map(|b| serde_json::from_str::<Value>(b).unwrap())
        .collect();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["value"], 1.5);
    assert_eq!(rows[0]["labels"], "engine=prod");
    assert_eq!(rows[0]["name"], "jobs_total");
    assert!(rows[0]["time"].as_str().unwrap().contains('T'));

    let schema = tools::call_tool(&s, "GetMetricSchema", &args(json!({"metric": "jobs_total"}))).await;
    let schema_parsed: Value = serde_json::from_str(&schema.text).unwrap();
    assert_eq!(schema_parsed["engine"], "prod");
    assert_eq!(schema_parsed["__name__"], "jobs_total");
}

#[tokio::test]
async fn retries_on_429_then_succeeds() {
    let server = MockServer::start().await;
    // The first request is rate limited with Retry-After: 0; the retry hits
    // the same server without a second mock and receives 404 (proving the
    // transport retried instead of giving up on the 429).
    Mock::given(method("GET"))
        .and(path("/api/v3/catalog/by-path/Samples/s/t"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "0"))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    let s = dremio_settings(&server.uri(), "");
    let outcome = tools::call_tool(
        &s,
        "GetTableOrViewLineage",
        &args(json!({"table_name": "Samples.s.t"})),
    )
    .await;
    assert!(outcome.text.contains("Unable to retrieve lineage"));
    let reqs = server.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 2, "expected the 429 to be retried once");
    // 429 retries are bounded by max_retries: a permanent 429 yields 1 + 3 requests.
    let server2 = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v3/catalog/by-path/Samples/s/t"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "0"))
        .mount(&server2)
        .await;
    let s2 = dremio_settings(&server2.uri(), "");
    let _ = tools::call_tool(
        &s2,
        "GetTableOrViewLineage",
        &args(json!({"table_name": "Samples.s.t"})),
    )
    .await;
    let reqs2 = server2.received_requests().await.unwrap();
    assert_eq!(reqs2.len(), 4);
}

#[tokio::test]
async fn descriptions_walk_parent_schemas() {
    let server = MockServer::start().await;
    // First call: table schema with description + tags.
    Mock::given(method("GET"))
        .and(path("/api/v3/catalog/by-path/Samples/s/t"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "ds-t",
            "name": "t",
            "path": ["Samples", "s", "t"],
            "fields": []
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v3/catalog/ds-t/collaboration/tag"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"tags": ["gold"]})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v3/catalog/ds-t/collaboration/wiki"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"text": "table wiki"})))
        .mount(&server)
        .await;
    // Parent schema "Samples" and "Samples.s".
    Mock::given(method("GET"))
        .and(path("/api/v3/catalog/by-path/Samples"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "sp", "name": "Samples", "path": ["Samples"], "fields": []
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v3/catalog/sp/collaboration/tag"))
        .respond_with(ResponseTemplate::new(500).set_body_string("nope"))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v3/catalog/sp/collaboration/wiki"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"text": "space wiki"})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v3/catalog/by-path/Samples/s"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "sc", "name": "s", "path": ["Samples", "s"], "fields": []
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v3/catalog/sc/collaboration/tag"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"tags": []})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v3/catalog/sc/collaboration/wiki"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"text": ""})))
        .mount(&server)
        .await;

    let s = dremio_settings(&server.uri(), "");
    let outcome = tools::call_tool(
        &s,
        "GetDescriptionOfTableOrSchema",
        &args(json!({"name": "\"Samples\".\"s\".\"t\""})),
    )
    .await;
    assert!(!outcome.is_error, "{}", outcome.text);
    let parsed: Value = serde_json::from_str(&outcome.text).unwrap();
    assert_eq!(parsed["\"Samples\".\"s\".\"t\""]["description"], "table wiki");
    assert_eq!(parsed["\"Samples\".\"s\".\"t\""]["tags"], json!(["gold"]));
    assert_eq!(parsed["\"Samples\""]["description"], "space wiki");
    assert!(parsed.get("\"Samples\".\"s\"").is_none());
}

#[tokio::test]
async fn cloud_endpoints_use_project_paths() {
    let server = MockServer::start().await;
    let project = "11111111-2222-3333-4444-555555555555";
    Mock::given(method("POST"))
        .and(path(format!("/v0/projects/{project}/sql")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "job-cloud"})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/v0/projects/{project}/job/job-cloud")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "jobState": "COMPLETED", "rowCount": 1, "queryType": "REST"
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/v0/projects/{project}/job/job-cloud/results")))
        .and(query_param("offset", "0"))
        .and(query_param("limit", "1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "rowCount": 1, "schema": [], "rows": [{"x": 42}]
        })))
        .mount(&server)
        .await;

    let s = dremio_settings(
        &server.uri(),
        &format!("  project_id: {project}\n"),
    );
    let outcome = tools::call_tool(&s, "RunSqlQuery", &args(json!({"query": "SELECT 42 AS x"}))).await;
    assert!(!outcome.is_error, "{}", outcome.text);
    assert_eq!(outcome.text, r#"{"result":[{"x":42}]}"#);
}

#[tokio::test]
async fn build_usage_report_consolidates_usage() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v0/projects"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"name": "proj", "id": "p1", "cloudId": "c1", "state": "ACTIVE",
             "createdAt": "Mon Jan 05 10:00:00 UTC 2026", "numberOfEngines": 1,
             "credentials": {"type": "ACCESS_KEY"}}
        ])))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v0/projects/p1/engines"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"id": "e1", "name": "eng1", "size": "SMALL_V1", "activeReplicas": 1,
             "minReplicas": 0, "maxReplicas": 1, "instanceFamily": "M5D", "state": "RUNNING",
             "queriedAt": "Mon Jan 05 10:00:00 UTC 2026",
             "statusChangedAt": "Mon Jan 05 10:00:00 UTC 2026",
             "maxConcurrency": 10, "cloudTags": [{"k": "v"}]}
        ])))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v0/usage"))
        .and(query_param("maxResults", "500"))
        .and(query_param("groupBy", "ENGINE"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{
                "id": "e1", "type": "ENGINE",
                "startTime": "2026-01-01T00:00:00Z", "endTime": "2026-01-02T00:00:00Z",
                "usage": 12.5
            }]
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v0/usage"))
        .and(query_param("maxResults", "500"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{
                "id": "p1", "type": "PROJECT",
                "startTime": "2026-01-01T00:00:00Z", "endTime": "2026-01-02T00:00:00Z",
                "usage": 5.0
            }, {
                "id": "p2", "type": "PROJECT",
                "startTime": "2026-01-01T00:00:00Z", "endTime": "2026-01-02T00:00:00Z",
                "usage": 0
            }]
        })))
        .mount(&server)
        .await;

    let s = dremio_settings(
        &server.uri(),
        "  project_id: 11111111-2222-3333-4444-555555555555\n",
    );
    let outcome = tools::call_tool(&s, "BuildUsageReport", &args(json!({}))).await;
    assert!(!outcome.is_error, "{}", outcome.text);
    let parsed: Value = serde_json::from_str(&outcome.text).unwrap();
    let rows = parsed["results"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["engine_id"], "e1");
    assert_eq!(rows[0]["project_id"], "p1");
    assert_eq!(rows[0]["usage"], 12.5);

    let by_project = tools::call_tool(&s, "BuildUsageReport", &args(json!({"by": "PROJECT"}))).await;
    assert!(!by_project.is_error, "{}", by_project.text);
    let blocks = by_project.blocks.as_ref().unwrap();
    assert_eq!(blocks.len(), 1); // zero-usage row filtered out
    let row: Value = serde_json::from_str(&blocks[0]).unwrap();
    assert_eq!(row["project_id"], "p1");
    assert_eq!(row["type"], "PROJECT");
}
