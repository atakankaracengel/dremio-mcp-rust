//! End-to-end HTTP transport tests for the Rust Dremio MCP server:
//! streamable-HTTP paths, OAuth discovery, 401 challenges, JWKS verification,
//! mock OAuth provider flow, remote tool registry merging/proxying.

use dremio_mcp_rust::api::oauth2::get_pkce_pair;
use dremio_mcp_rust::server::mock_auth::MockJwtIssuer;
use dremio_mcp_rust::server::DremioMcpServer;
use dremio_mcp_rust::settings::{settings_from_sources, Settings};
use dremio_mcp_rust::tool_type::ToolType;
use reqwest::redirect::Policy;
use serde_json::{json, Value};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

async fn spawn_app(server: DremioMcpServer) -> String {
    let app = dremio_mcp_rust::server::http::build_app(server, true);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await;
    });
    format!("http://{addr}")
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(15))
        .build()
        .unwrap()
}

fn sse_messages(text: &str) -> Vec<Value> {
    let mut out = Vec::new();
    for chunk in text.split("\n\n") {
        let data: Vec<&str> = chunk
            .lines()
            .filter_map(|l| l.strip_prefix("data:"))
            .map(|s| s.trim())
            .collect();
        if !data.is_empty() {
            if let Ok(v) = serde_json::from_str::<Value>(&data.join("\n")) {
                out.push(v);
            }
        }
    }
    out
}

async fn mcp_post(
    client: &reqwest::Client,
    url: &str,
    token: Option<&str>,
    body: Value,
) -> reqwest::Response {
    let mut req = client
        .post(url)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .header("MCP-Protocol-Version", "2025-06-18")
        .json(&body);
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    req.send().await.unwrap()
}

async fn rpc_result(resp: reqwest::Response) -> Value {
    let text = resp.text().await.unwrap();
    let msgs = sse_messages(&text);
    msgs.into_iter()
        .find(|m| m.get("id").is_some())
        .unwrap_or_else(|| panic!("no JSON-RPC response in: {text}"))
}

#[tokio::test]
async fn mock_mode_oauth_flow_and_streamable_http() {
    let settings = Arc::new(RwLock::new(Settings::default()));
    let issuer = Arc::new(MockJwtIssuer::new("http://127.0.0.1", 3600, 86400));
    let server = DremioMcpServer::new(
        ToolType::FOR_SELF,
        settings,
        true,
        Some(issuer),
        true,
    );
    let base = spawn_app(server).await;
    let c = client();

    // Health + OAuth discovery metadata
    let r = c.get(format!("{base}/healthz")).send().await.unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.text().await.unwrap(), "OK");

    let md: Value = c
        .get(format!("{base}/.well-known/oauth-protected-resource"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(md["resource"], format!("{base}/mcp"));
    // Mock mode advertises the mock issuer URL (configured at startup with host/port).
    assert_eq!(md["authorization_servers"][0], "http://127.0.0.1");

    let md: Value = c
        .get(format!(
            "{base}/.well-known/oauth-protected-resource/mcp/11111111-2222-3333-4444-555555555555"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        md["resource"],
        format!("{base}/mcp/11111111-2222-3333-4444-555555555555")
    );

    let asmd: Value = c
        .get(format!("{base}/.well-known/oauth-authorization-server"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(asmd["issuer"], base);
    assert_eq!(asmd["authorization_endpoint"], format!("{base}/oauth/authorize"));
    assert_eq!(asmd["token_endpoint"], format!("{base}/oauth/token"));
    assert_eq!(asmd["registration_endpoint"], format!("{base}/oauth/register"));
    assert_eq!(asmd["code_challenge_methods_supported"], json!(["S256"]));

    // 401 without a token, with RFC 9728 resource_metadata challenge
    let r = mcp_post(&c, &format!("{base}/mcp"), None, json!({"jsonrpc":"2.0","id":1,"method":"tools/list"})).await;
    assert_eq!(r.status(), 401);
    let wa = r.headers().get("www-authenticate").unwrap().to_str().unwrap().to_string();
    assert_eq!(
        wa,
        format!("Bearer resource_metadata=\"{base}/.well-known/oauth-protected-resource/mcp\"")
    );

    // 401 with an invalid bearer token adds error="invalid_token"
    let r = mcp_post(&c, &format!("{base}/mcp"), Some("bogus"), json!({"jsonrpc":"2.0","id":1,"method":"tools/list"})).await;
    assert_eq!(r.status(), 401);
    let wa = r.headers().get("www-authenticate").unwrap().to_str().unwrap().to_string();
    assert!(wa.ends_with(", error=\"invalid_token\""), "{wa}");

    // Dynamic client registration
    let reg: Value = c
        .post(format!("{base}/oauth/register"))
        .json(&json!({"client_name": "test", "redirect_uris": ["http://localhost:9999/cb"]}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(reg["client_id"].as_str().unwrap().starts_with("mock-"));
    assert_eq!(reg["token_endpoint_auth_method"], "none");

    // Authorization code + PKCE
    let (verifier, challenge) = get_pkce_pair(96);
    let auth_url = format!(
        "{base}/oauth/authorize?client_id={}&redirect_uri=http%3A%2F%2Flocalhost%3A9999%2Fcb&state=xyz&code_challenge={challenge}&code_challenge_method=S256",
        reg["client_id"].as_str().unwrap()
    );
    let r = c.get(&auth_url).send().await.unwrap();
    assert_eq!(r.status(), 302);
    let loc = r.headers().get("location").unwrap().to_str().unwrap().to_string();
    assert!(loc.starts_with("http://localhost:9999/cb?"));
    assert!(loc.contains("state=xyz"));
    let code = loc
        .split("code=")
        .nth(1)
        .unwrap()
        .split('&')
        .next()
        .unwrap()
        .to_string();
    let code = percent_encoding::percent_decode_str(&code).decode_utf8().unwrap().to_string();

    // Wrong PKCE verifier is rejected
    let r = c
        .post(format!("{base}/oauth/token"))
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", code.as_str()),
            ("code_verifier", "wrong-verifier"),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    assert_eq!(r.json::<Value>().await.unwrap()["error"], "invalid_grant");

    // Fresh code, correct verifier
    let r = c.get(&auth_url).send().await.unwrap();
    let loc = r.headers().get("location").unwrap().to_str().unwrap().to_string();
    let code = loc.split("code=").nth(1).unwrap().split('&').next().unwrap().to_string();
    let code = percent_encoding::percent_decode_str(&code).decode_utf8().unwrap().to_string();
    let tokens: Value = c
        .post(format!("{base}/oauth/token"))
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", code.as_str()),
            ("code_verifier", verifier.as_str()),
        ])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(tokens["token_type"], "Bearer");
    assert_eq!(tokens["expires_in"], 3600);
    let access = tokens["access_token"].as_str().unwrap().to_string();
    let refresh = tokens["refresh_token"].as_str().unwrap().to_string();

    // Unsupported grant type
    let r = c
        .post(format!("{base}/oauth/token"))
        .form(&[("grant_type", "client_credentials")])
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    assert_eq!(r.json::<Value>().await.unwrap()["error"], "unsupported_grant_type");

    // Refresh rotates tokens; the old refresh token is single-use
    let refreshed: Value = c
        .post(format!("{base}/oauth/token"))
        .form(&[("grant_type", "refresh_token"), ("refresh_token", refresh.as_str())])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let new_access = refreshed["access_token"].as_str().unwrap().to_string();
    // The JWT may be byte-identical when issued in the same second (same
    // iat/exp claims), but the refresh token is always rotated.
    assert_ne!(refreshed["refresh_token"].as_str().unwrap(), refresh);
    let _ = access;
    let r = c
        .post(format!("{base}/oauth/token"))
        .form(&[("grant_type", "refresh_token"), ("refresh_token", refresh.as_str())])
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);

    // MCP over streamable HTTP with the mock access token
    let mcp = format!("{base}/mcp");
    let init = rpc_result(
        mcp_post(&c, &mcp, Some(&new_access), json!({
            "jsonrpc":"2.0","id":1,"method":"initialize",
            "params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1.0"}}
        }))
        .await,
    )
    .await;
    assert_eq!(init["result"]["serverInfo"]["name"], "Dremio");
    assert_eq!(init["result"]["capabilities"]["tools"]["listChanged"], false);
    assert!(init["result"].get("instructions").is_none());

    let list = rpc_result(mcp_post(&c, &mcp, Some(&new_access), json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})).await).await;
    let names: Vec<&str> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"RunSqlQuery"));
    assert!(names.contains(&"GetSchemaOfTable"));
    // default mode FOR_SELF hides data-pattern-only tools that are not FOR_SELF
    assert!(!names.contains(&"DiscoverDynamicTools"));

    // Project-scoped path is rewritten to /mcp and gets a mock tool answer
    let project_path = format!("{base}/mcp/11111111-2222-3333-4444-555555555555");
    let call = rpc_result(
        mcp_post(&c, &project_path, Some(&new_access), json!({
            "jsonrpc":"2.0","id":3,"method":"tools/call",
            "params":{"name":"RunSqlQuery","arguments":{"query":"SELECT 1"}}
        }))
        .await,
    )
    .await;
    assert_eq!(call["result"]["isError"], false);
    let text = call["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("\"mock\": true"));

    // Resources + prompts
    let resources = rpc_result(mcp_post(&c, &mcp, Some(&new_access), json!({"jsonrpc":"2.0","id":4,"method":"resources/list"})).await).await;
    assert_eq!(resources["result"]["resources"][0]["uri"], "dremio://hints");
    assert!(resources["result"]["resources"][0]["description"]
        .as_str()
        .unwrap()
        .starts_with("Dremio cluster has few key diminsions"));
    let prompts = rpc_result(mcp_post(&c, &mcp, Some(&new_access), json!({"jsonrpc":"2.0","id":5,"method":"prompts/list"})).await).await;
    assert_eq!(prompts["result"]["prompts"][0]["name"], "System Prompt");
    assert_eq!(prompts["result"]["prompts"][0]["arguments"], json!([]));
}

#[tokio::test]
async fn jwks_verification_accepts_valid_and_rejects_bad_tokens() {
    // Serve the test JWKS from a tiny local HTTP server.
    let jwks_body = include_str!("fixtures/test_jwks.json").to_string();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let jwks_addr = listener.local_addr().unwrap();
    let jwks_app = axum::Router::new().route(
        "/jwks",
        axum::routing::get(move || {
            let body = jwks_body.clone();
            async move {
                (
                    [(http::header::CONTENT_TYPE, "application/json")],
                    body,
                )
            }
        }),
    );
    tokio::spawn(async move {
        let _ = axum::serve(listener, jwks_app).await;
    });

    let yaml = format!(
        "dremio:\n  uri: http://127.0.0.1:9\n  pat: test-pat\n  enable_remote_tools: false\n  jwks_uri: http://{jwks_addr}/jwks\n  jwks_cache_lifespan: 3600\n  jwks_token_expiry_buffer_secs: 60\ntools:\n  server_mode: FOR_SELF\n"
    );
    let settings = settings_from_sources(Some(&yaml), &Default::default()).unwrap();
    let shared = Arc::new(RwLock::new(settings));
    let server = DremioMcpServer::new(ToolType::FOR_SELF, shared, false, None, true);
    let base = spawn_app(server).await;
    let c = client();

    // Signed test tokens (precomputed; the signing key is NOT part of this repository).
    // The matching public JWKS lives in tests/fixtures/test_jwks.json.
    const VALID: &str = "eyJhbGciOiJSUzI1NiIsImtpZCI6InRlc3Qta2lkIiwidHlwIjoiSldUIn0.eyJzdWIiOiJ1MSIsImF1ZCI6Im9yZy0xIiwiZXhwIjo0MDcwOTA4ODAwfQ.tjyzdBYhy4fjNLbURj3T_C_6FhQ0zR3xCyAFsgABsikQX5XcoUH8faMzDMsiw4mGuO26mvFyDPNLCVkwbk6__4eLMt-VO9JoYu3cNsAUui4RQCH1KtJnvBg_qSp8hxfc0ga_TLylWsbIZLsSCVxII-F552mDqQvf9sLA9EGYlP_Jgb6NDnLCt9Rr0BFzKiLKXC_W-NNYQjrFGiHK-PFcZYXzQJbP2j87fq-Us2VufXcGVDg23Zpnb8HPr9WMpHtA_x-EFeHAdOTLzo1SOfGUzdsuArRzTQyeq-pAFa-6X4ffE5b4wi8iFVaPazYlPeUiy2JoUK5NiBHA-QKlceyjwg";
    const EXPIRED: &str = "eyJhbGciOiJSUzI1NiIsImtpZCI6InRlc3Qta2lkIiwidHlwIjoiSldUIn0.eyJzdWIiOiJ1MSIsImF1ZCI6Im9yZy0xIiwiZXhwIjoxMDAwMDAwMDAwfQ.sQhANUa0Ii9JXzqHlaQre4nAODWBIIu76UyKVDMOq6_e30bhfDp0XmFjYiFathh0nhDb-jmSlMBTJG-B6YqHnCEXlrfr2jxPjq_AKNib1N5ldO7kVHCr797GCc63fXCNU25-r2ewnFMDIZGI-9E3HIf6S2HDA_PCRe8qfuStH4CJeg1-dBUt_zy05xkD0qPkurjIV1aUYJrJmMEemuDmwQvlX8SxJX5vvdIGI0SMVSO0Wr0njLnBUlko_uEktNJ8UX2cbXUfYN3v0ymofJwbAN_l4G8lfbr_94O0xKgfqajredMTcrW1R4U2-PNZWC9TZj9DUdkT-IQWCtRLyABxpA";
    const WRONG_SIG: &str = "eyJhbGciOiJSUzI1NiIsImtpZCI6InRlc3Qta2lkIiwidHlwIjoiSldUIn0.eyJzdWIiOiJ1MSIsImF1ZCI6Im9yZy0xIiwiZXhwIjo0MDcwOTA4ODAwfQ.LYwwLYA310_claKWNW6s703R4yn6BF8QTwF3iZCAzOSnwHAEo56lIozjUfIZ33KCGXjKtO3KA7lKds6lFoJaMNQ5kcrZw8f6nCdVwAb3sAz6xqsSwBqvwrBbD5rA9SpNa1xeW4XjgrNbZ1E0rrQn-OMeBcUMmpIR1Yazao2Qt9kLLTtS9THbs0n3FUtapqxWJOdQK73dB-SXHhmbyaAQV3uV-MPy40Wo4bLVGbvFhe2NqCZ5HSlPyFsG68s2ZDqUrFp1F5I1Igj2PqiVTthvS0TUuLuSABYQ-kmpXHB_PTJNSRnOb2g3TSh7kbUtAjGSkIJ9BTTvBzUbAUOZFa9Jyw";
    const UNKNOWN_KID: &str = "eyJhbGciOiJSUzI1NiIsImtpZCI6Im90aGVyIiwidHlwIjoiSldUIn0.eyJzdWIiOiJ1MSIsImF1ZCI6Im9yZy0xIiwiZXhwIjo0MDcwOTA4ODAwfQ.MHDDKcK1vMOnGb35ZLPy3iHBeW6uS1tZvN1ywXsFw-j5_Rou2XsUDONzD_wOWeTjD8eibIs6KNFLfCwFtJc9eNl3cN7z2Arg10ysjohwc429x4yYOAd0YQV9A9CXuDi01zc08kquCKPvLBmXMiMg4JEEwcXLsZAc1LEzfBI8ZahluBq1NwYNmtrabiS1s2_gC7xjlFdQeU4xTi51MkhSTOaqwGRBvO5wDyZu1nuczXJ7x-umSIVEEW62BJVVY2sf0nvd4U0oV60rYO20SW5SzQdA1aKh7642Dv-1U4KCijOpAljgudMJNEz6kZv9kt39RFBP2vUASPZkzyWuU-XNoA";
    const NO_EXP: &str = "eyJhbGciOiJSUzI1NiIsImtpZCI6InRlc3Qta2lkIiwidHlwIjoiSldUIn0.eyJzdWIiOiJ1MSIsImF1ZCI6Im9yZy0xIn0.ijDPh5mMK7ZwQ2RXS2sMtvgmZBHJonhvwOVGkwroIrTe4_Sr4JZILU7NJMz-hsrHsiT7040TdEf4qTApFOSAys_3C4eGaguG8jburBoUtltjcB-HdDQnRGqyBQT6uLJ0AzMo8-0Bg5ZAEaUWIDjqMxP_S5ohrXJXXx5FaC87fm5i-fDA5Llb_iy3xQ9TkHOv8C8WfdCDAJz7fBZvyaYB-ot_Iljan85Bj6_M_GT2Fis827LFr5TNCTP3BxDCL8w_xdILNaGrZoXEmSyjIMf64PXvJgWVuW7my9yoYQWZ0qjpWZeJmevAvNy0qhdFyTZFUfXYwRfnJj6gZiVg0lxc9Q";

    let probe = |token: &str| {
        let c = c.clone();
        let token = token.to_string();
        let url = format!("{base}/mcp");
        async move {
            let r = mcp_post(&c, &url, Some(&token), json!({"jsonrpc":"2.0","id":1,"method":"tools/list"})).await;
            let status = r.status().as_u16();
            let wa = r
                .headers()
                .get("www-authenticate")
                .map(|v| v.to_str().unwrap().to_string())
                .unwrap_or_default();
            (status, wa)
        }
    };

    assert_eq!(probe(VALID).await.0, 200);
    assert_eq!(probe(NO_EXP).await.0, 200);
    let (status, wa) = probe(EXPIRED).await;
    assert_eq!(status, 401);
    assert!(wa.ends_with(", error=\"invalid_token\""), "{wa}");
    assert_eq!(probe(WRONG_SIG).await.0, 401);
    assert_eq!(probe(UNKNOWN_KID).await.0, 401);
    assert_eq!(probe("not-a-jwt").await.0, 401);
}

#[tokio::test]
async fn remote_tools_are_merged_hidden_and_proxied_over_http() {
    let dremio = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v4/ai/tools"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "tools": [
                {"name": "RemoteEcho", "description": "Echoes a message", "inputSchema": {"type": "object", "properties": {"msg": {"type": "string"}}}},
                {"name": "runSql", "description": "Remote SQL", "inputSchema": {"type": "object"}}
            ]
        })))
        .mount(&dremio)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/v4/ai/tools/RemoteEcho:invoke"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"result": {"value": "hello"}})))
        .mount(&dremio)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v3/catalog/by-path/Samples/s/t"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "ds-1", "name": "t", "path": ["Samples", "s", "t"],
            "fields": [{"name": "a", "type": {"name": "INTEGER"}}]
        })))
        .mount(&dremio)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v3/catalog/ds-1/collaboration/tag"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"tags": ["gold"]})))
        .mount(&dremio)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v3/catalog/ds-1/collaboration/wiki"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"text": "wiki"})))
        .mount(&dremio)
        .await;

    let yaml = format!(
        "dremio:\n  uri: {}\n  pat: test-pat\n  enable_remote_tools: true\ntools:\n  server_mode: FOR_SELF,DYNAMIC_REMOTE_TOOLS\n",
        dremio.uri()
    );
    let settings = settings_from_sources(Some(&yaml), &Default::default()).unwrap();
    let shared = Arc::new(RwLock::new(settings));
    let server = DremioMcpServer::new(
        ToolType::FOR_SELF.union(ToolType::DYNAMIC_REMOTE_TOOLS),
        shared,
        false,
        None,
        true,
    );
    let base = spawn_app(server).await;
    let c = client();
    let mcp = format!("{base}/mcp");

    // Any non-empty bearer token is accepted when no jwks_uri is configured
    // (the token is forwarded to Dremio, which validates it).
    let r = mcp_post(&c, &mcp, None, json!({"jsonrpc":"2.0","id":1,"method":"tools/list"})).await;
    assert_eq!(r.status(), 401);

    let list = rpc_result(mcp_post(&c, &mcp, Some("my-token"), json!({"jsonrpc":"2.0","id":1,"method":"tools/list"})).await).await;
    let tools = list["result"]["tools"].as_array().unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    // Remote tools are appended; locals superseded by remote equivalents are hidden.
    assert!(names.contains(&"RemoteEcho"));
    assert!(names.contains(&"runSql"));
    assert!(!names.contains(&"RunSqlQuery"), "runSql remote equivalent should hide local RunSqlQuery");
    assert!(names.contains(&"DiscoverDynamicTools"));
    assert!(names.contains(&"CallDynamicTool"));
    let echo = tools.iter().find(|t| t["name"] == "RemoteEcho").unwrap();
    assert_eq!(echo["description"], "Echoes a message");
    assert_eq!(echo["inputSchema"]["properties"]["msg"]["type"], "string");

    // Unknown tool name is proxied to the Dremio AI tool registry.
    let res = rpc_result(
        mcp_post(&c, &mcp, Some("my-token"), json!({
            "jsonrpc":"2.0","id":2,"method":"tools/call",
            "params":{"name":"RemoteEcho","arguments":{"msg":"hello"}}
        }))
        .await,
    )
    .await;
    assert_eq!(res["result"]["isError"], false);
    let text: Value = serde_json::from_str(res["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(text["result"]["value"], "hello");
    assert_eq!(res["result"]["structuredContent"]["result"]["value"], "hello");

    // Static tool call with token override: the bearer token is forwarded to Dremio.
    let res = rpc_result(
        mcp_post(&c, &mcp, Some("my-token"), json!({
            "jsonrpc":"2.0","id":3,"method":"tools/call",
            "params":{"name":"GetSchemaOfTable","arguments":{"table_name":"\"Samples\".\"s\".\"t\""}}
        }))
        .await,
    )
    .await;
    assert_eq!(res["result"]["isError"], false);
    let schema: Value = serde_json::from_str(res["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(schema["tags"], json!(["gold"]));
    assert_eq!(schema["description"], "wiki");
    let reqs = dremio.received_requests().await.unwrap();
    let catalog_req = reqs
        .iter()
        .find(|r| r.url.path() == "/api/v3/catalog/by-path/Samples/s/t")
        .unwrap();
    assert_eq!(
        catalog_req.headers.get("authorization").unwrap().to_str().unwrap(),
        "Bearer my-token"
    );

    // Static tool without request overrides (no bearer) is rejected before calling.
    let r = mcp_post(&c, &mcp, Some(""), json!({"jsonrpc":"2.0","id":4,"method":"tools/list"})).await;
    assert_eq!(r.status(), 401);
}


