# dremio-mcp-rust

Rust port of the [Dremio MCP server](https://github.com/dremio/dremio-mcp) (Python/FastMCP).
Single static-style binary, same configuration file, same tools, same transports, same
HTTP endpoints. Licensed under Apache-2.0 like the original.

> **Unofficial port.** This project is not affiliated with, endorsed by, or sponsored by
> Dremio Corporation. "Dremio" is a trademark of Dremio Corporation.

## Compared with the official `dremio-mcp` (Python)

| | Official [dremio/dremio-mcp](https://github.com/dremio/dremio-mcp) | `dremio-mcp-rust` |
|---|---|---|
| Language / runtime | Python 3.11+ (FastMCP, asyncio, pandas) | Rust (tokio, rmcp 3.17, axum) |
| Distribution | Source + `uv`/pip + 175 MB `.venv` or Docker image | One binary (28.8 MB), no runtime |
| MCP transports | stdio, streamable-HTTP (stateless) | identical |
| MCP tools | 15 tools, `dremio://hints` resource, `System Prompt` prompt | identical names, descriptions and input schemas |
| Modes | `FOR_SELF`, `FOR_PROMETHEUS`, `FOR_DATA_PATTERNS`, `EXPERIMENTAL`, `DYNAMIC_REMOTE_TOOLS` | identical |
| Auth (HTTP) | bearer token, JWKS (RS256/ES256/ES384/ES512), PAT→JWT exchange, RFC 9728/8414 metadata, `--mock` OAuth provider | identical (ES512 not enabled) |
| Remote AI tools | registry merge + proxy in HTTP mode | identical |
| Prometheus metrics | separate port, `prometheus_client` | separate port, same metric names/labels |
| Config | YAML + `.env` + `DREMIOAI_*`, 60 s runtime reload, LaunchDarkly flags | identical |
| CLI | `run`, `config list/create`, `tools list/invoke` | identical (plus plain-text `tools list`) |
| LangChain / BeeAI agents | yes | not ported (server scope) |
| License | Apache-2.0 | Apache-2.0 (derivative work, see [NOTICE](NOTICE)) |

### Performance

Measured on the same Windows machine, same config and same local mock Dremio/Prometheus
backend, release build of the Rust port (3 cold stdio runs × 100 local calls + 15 mock-backed
calls; HTTP: 60 `tools/call` requests). Real Dremio latency dominates production timings, so
these numbers show the fixed overhead of each implementation.

| Metric | Official (Python) | `dremio-mcp-rust` | Speed-up |
|---|---:|---:|---:|
| Cold start + `initialize` (stdio) | 3,764 ms | **116 ms** | ~32× |
| `tools/list` | 2.26 ms | 0.76 ms | ~3× |
| Local tool call (`GetUsefulSystemTableNames`) | 0.834 ms | 0.147 ms | ~5.7× |
| `GetSchemaOfTable` (mock Dremio) | 5.83 ms | 0.99 ms | ~5.9× |
| `RunSqlQuery` (mock Dremio) | 6.17 ms | 1.49 ms | ~4.1× |
| `RunPromQL` (mock Prometheus) | 4.29 ms | 0.64 ms | ~6.7× |
| Memory, stdio (process tree) | 166.8 MB | **20.4 MB** | ~8× less |
| HTTP server ready (`/healthz`) | 4,292 ms | 508 ms | ~8.5× |
| HTTP `POST /mcp` tool call | 8.86 ms (p95 26.8) | 1.47 ms (p95 16.2) | ~6× |
| HTTP `RunSqlQuery` | 16.77 ms | 2.75 ms | ~6× |
| Memory, HTTP | 176.3 MB | 21.6 MB | ~8× less |
| Package size | 174.5 MB (`.venv`) | 28.8 MB (single `.exe`) | ~6× smaller |

Behavioural parity was verified against the Python original (see [Parity verification](#parity-verification)):
all tool calls, schemas, HTTP endpoints, OAuth/JWKS flows and mock mode returned the same
results; the only differences are listed under [Differences from the Python original](#differences-from-the-python-original).

## Features

- **Transports**: `stdio` (default) and stateless `streamable-http` (`--enable-streaming-http`).
- **HTTP endpoints**: `/mcp`, `/mcp/{project_id}[/...]`, `/healthz`,
  `/.well-known/oauth-protected-resource[/{resource_path}]`,
  `/.well-known/oauth-authorization-server`, `/mcp/{project_id}/.well-known/oauth-authorization-server`.
- **Auth (streamable HTTP)**: `WWW-Authenticate` challenges with RFC 9728 `resource_metadata`,
  JWKS (RS256/ES256/ES384) JWT verification with cached keyset + refresh-retry, implicit
  Dremio PAT → JWT exchange (RFC 8693), `extract_org_id_from_jwt`, `--mock` OAuth2 provider
  (dynamic client registration, PKCE S256, refresh tokens).
- **Tools** (mode filtered like upstream `ToolType` flags):
  `RunSqlQuery` (SELECT-only guard unless `allow_dml`, byte-budget truncation),
  `BuildUsageReport` (cloud), `GetUsefulSystemTableNames`, `GetSchemaOfTable`,
  `GetTableOrViewLineage`, `SearchTableAndViews` (semantic-layer enrichment, dynamic
  description), `SearchMetrics`, `GetTableRelationships`, `DiscoverDynamicTools`,
  `CallDynamicTool`, `GetRelevantMetrics`, `GetMetricSchema`, `RunPromQL`,
  `GetDescriptionOfTableOrSchema`.
- **Resource** `dremio://hints` and **Prompt** `System Prompt`.
- **Remote AI tools**: `tools/list` merges Dremio's remote tool registry and hides local
  equivalents; unknown tool calls are proxied to `/ai/tools/{name}:invoke`.
- **Prometheus metrics** on a separate port (same metric names/labels as upstream).
- **Configuration**: YAML via `-c/--cfg` (default `~/.config/dremioai/config.yaml`), `.env`,
  and `DREMIOAI_*` environment variables (`__` nested delimiter, e.g.
  `DREMIOAI_DREMIO__URI`, `DREMIOAI_TOOLS__SERVER_MODE`). Runtime-mutable settings are
  reloaded every 60 s. LaunchDarkly feature flags are evaluated when `launchdarkly.sdk_key`
  is set.
- **CLI**: `run`, `config list`, `config create dremioai|claude`, `tools list`, `tools invoke`.
- **OAuth2 login** for Dremio Cloud (`oauth2.client_id` + PKCE browser flow, refresh token
  grant, tokens written back to the config file).

## Quick start (release binary)

The binary contains no Dremio URL or token. Each user supplies their own connection
details through a config file, environment variables, or the `config create` command.

1. Download `dremio-mcp-server-v<version>-windows-x86_64.exe` from the
   [Releases](https://github.com/atakankaracengel/dremio-mcp-rust/releases) page (rename it to
   `dremio-mcp-server.exe` if you like) and verify its `.sha256` file.

2. Create your config file (`~/.config/dremioai/config.yaml`, on Windows
   `%USERPROFILE%\.config\dremioai\config.yaml`):

   ```powershell
   dremio-mcp-server.exe config create dremioai --uri https://dremio.example.com:9047 `
       --pat <your-dremio-PAT> --mode FOR_SELF --mode FOR_DATA_PATTERNS
   # --uri also accepts: prod | prodemea | https://api.dremio.cloud
   # Dremio Cloud: add --project-id <uuid>
   ```

   Or write the file by hand:

   ```yaml
   dremio:
     uri: https://dremio.example.com:9047
     pat: "@C:/Users/<you>/.config/dremioai/pat.txt"   # @file reads the token from a file; or put the raw PAT
     # project_id: <uuid>                              # Dremio Cloud only
   tools:
     server_mode: FOR_SELF,FOR_DATA_PATTERNS
   ```

   Or skip the file and use environment variables (`__` is the nesting delimiter):

   ```powershell
   $env:DREMIOAI_DREMIO__URI  = "https://dremio.example.com:9047"
   $env:DREMIOAI_DREMIO__PAT  = "<your-dremio-PAT>"
   ```

3. Point your MCP client at the binary. Example for Claude Desktop / Cursor / OpenCode-style
   `mcpServers` config:

   ```json
   {
     "mcpServers": {
       "dremio": {
         "command": "C:\\path\\to\\dremio-mcp-server.exe",
         "args": ["run", "-c", "C:\\Users\\<you>\\.config\\dremioai\\config.yaml"]
       }
     }
   }
   ```

   `dremio-mcp-server.exe config create claude` writes this entry into the Claude Desktop
   config automatically. Without `-c` the binary uses the default config path above.

4. Keep credentials out of source control: the PAT may also be referenced as `@path/to/file`
   (read at startup) or supplied via `DREMIOAI_DREMIO__PAT`. Never commit `config.yaml` or a
   token file.

## Build

```powershell
cargo build            # debug
cargo build --release  # release binary in target/release/dremio-mcp-server(.exe)
cargo test             # 47 unit + integration + HTTP tests
```

For distributable builds, remap local source paths so your username/home directory do not
end up in panic-location strings inside the binary:

```powershell
$env:RUSTFLAGS = "--remap-path-prefix=$env:USERPROFILE=cargo"
# also trim absolute paths from C sources compiled by MSVC (e.g. aws-lc-sys);
# add the 8.3 short path variant too if your profile has one (dir /x C:\Users)
$env:CFLAGS_x86_64_pc_windows_msvc = "/d1trimfile:$env:USERPROFILE"
cargo build --release
```

## Usage

```powershell
# create a config file interactively (writes ~/.config/dremioai/config.yaml)
dremio-mcp-server config create dremioai --uri prod --pat <pat> --project-id <uuid> `
    --mode FOR_SELF --mode FOR_DATA_PATTERNS

# stdio (for Claude Desktop / IDE MCP clients)
dremio-mcp-server run -c <config.yaml>

# streamable HTTP
dremio-mcp-server run -c <config.yaml> --enable-streaming-http --host 127.0.0.1 --port 8000

# mock OAuth provider for client sanity testing (no Dremio needed)
dremio-mcp-server run --mock --host 127.0.0.1 --port 8000

# list / invoke tools without an MCP client
dremio-mcp-server tools list -m FOR_SELF
dremio-mcp-server tools invoke -t RunSqlQuery -c <config.yaml> "query=SELECT 1"
```

### Config file

```yaml
log_level: INFO
dremio:
  uri: https://api.dremio.cloud   # or prod | prodemea | https://host:9047
  pat: "@~/.config/dremioai/token.txt"   # @file references are resolved; or a raw PAT
  project_id: 11111111-2222-3333-4444-555555555555   # required for Dremio Cloud
  enable_search: false            # experimental gate (SearchTableAndViews)
  allow_dml: false
  enable_remote_tools: true
  enable_semantic_layer: false
  max_result_bytes: 204800
  search_topN: 10
  api:
    polling_interval: 1
    job_timeout_secs: 600          # SQL job timeout; job is cancelled when exceeded (0 = no timeout)
    http_retry: { max_retries: 20, initial_delay: 1.0, max_delay: 60.0, backoff_multiplier: 2.0 }
  metrics: { enabled: true, port: 9091 }
  # streamable-HTTP auth options:
  # jwks_uri: https://tenant.auth0.com/.well-known/jwks.json
  # implicit_pat_exchange: true
  # jwks_cache_lifespan: 3600
  # jwks_token_expiry_buffer_secs: 60
  # extract_org_id_from_jwt: false
  # auth_issuer_uri_override: https://login.example.com
  # auth_resource_uri_override: https://mcp.example.com
tools:
  server_mode: FOR_SELF,FOR_DATA_PATTERNS   # or FOR_PROMETHEUS, EXPERIMENTAL, DYNAMIC_REMOTE_TOOLS
launchdarkly:
  sdk_key: null
prometheus:
  uri: http://localhost:8428
  token: <token>
```

## Differences from the Python original

- `GetSchemaOfTable` with a **list** input uses all path components (upstream passes only
  the first element due to a bug); dot-separated string input behaves identically.
- `--mock` mode: `/.../oauth-protected-resource` works (upstream raises a 500 because
  `MockJWTIssuer` has no `issuer` attribute) and mock tool calls return the intended
  `{"mock": true, "tool": ..., "result": []}` (upstream's `mock_invoke(**kwargs)` fails
  pydantic validation with `kwargs: Field required`).
- `System Prompt` / `prompts/get`: the instructions text is the base block only, matching
  upstream (its `system_prompt()` computes the tool summary but never interpolates it).
- Server `initialize` reports `serverInfo.name = "Dremio"` with this crate's version
  (upstream reports the `mcp` library version).
- `tools list` prints a plain table; `config create claude` registers the compiled binary
  (`dremio-mcp-server run`) instead of `uv run ...`.
- LangChain/BeeAI integration modules are not ported (server-only scope).
- LaunchDarkly integer flags are read via the SDK's float variation and rounded.
- Scoped `loggers` are logged but all targets use the global `log_level`.
- Metrics exposition uses the same family names (`mcp_tool_invocations_total`, ...) and
  the `project_id="None"` label when unset, like `prometheus_client`; the `_created`
  timestamp series of the Python client is not emitted.
- Remote tool registry merging/proxying applies to the streamable-HTTP server only, like
  upstream's `FastMCPServerWithAuthToken` (stdio serves static tools only).
- **SQL job timeout + cancellation:** `RunSqlQuery` job polling is bounded by
  `dremio.api.job_timeout_secs` (default 600 s, `0` disables). When the timeout is exceeded the
  job is cancelled with `POST .../job/{id}/cancel` (cloud: `/v0/projects/{project_id}/job/{id}/cancel`)
  and the tool returns a `timed out ... and was cancelled` error. Upstream polls forever.
- **Unparseable SQL is rejected:** the SELECT-only guard requires the query to parse as a single
  `SELECT`/`WITH`/`UNION` statement; SQL that cannot be parsed returns an error instead of
  falling back to a keyword regex (upstream lets unparseable SQL through if it contains no
  obvious DML keyword). `allow_dml: true` still bypasses the guard.

## Parity verification

Checked against the Python original with a deterministic mock Dremio/Prometheus backend:

- stdio: `initialize`, `tools/list` (names, descriptions, input schemas), `resources/list`,
  `resources/read`, `prompts/list`, `prompts/get` and tool results are identical.
- streamable HTTP (software config): 54/55 probes identical (healthz, OAuth discovery,
  protected-resource metadata, 401 challenges, initialize, tools/list with remote-tool
  merging and live descriptions, all 15 tools incl. semantic layer/dynamic tools/usage,
  resources, prompts, `/mcp/{project_id}` rewriting). The one difference is the parse
  error code for a deliberately malformed `initialize` request.
- streamable HTTP (cloud config with `project_id`): 35/35 identical (RFC 8414 metadata,
  project-scoped challenges/paths, `BuildUsageReport` by ENGINE/PROJECT, cloud API bases).
- JWKS auth: 8/8 identical (valid, expired, expiry-buffer, wrong signature, unknown kid,
  opaque token, missing exp, array audience).
- mock OAuth mode: registration, authorize (302), PKCE exchange/rejection, refresh
  rotation, unsupported grant and MCP calls match apart from the two upstream bugs above.
- Prometheus metrics: same metric family names and labels on the separate metrics port.

## Tests

50 tests (`cargo test`):

- `src/**` (31 unit tests): config/YAML/env parsing, PAT resolution, cloud issuer rewrite,
  retry delay math, tool visibility rules, SQL guard, payload truncation, OAuth metadata,
  PKCE, mock JWT issuer, Dremio PAT detection, Dremio job/results flow (wiremock), metrics
  exposition.
- `tests/integration.rs` (16 tests): end-to-end tool calls against a mock Dremio/Prometheus
  server (SQL run + truncation + job failure + job timeout/cancel (software & cloud) +
  unparseable-SQL rejection, schema with tags/wiki, lineage error mapping, search with
  schemas, dynamic remote tools, PromQL, 429 retries, usage report, cloud paths).
- `tests/http_server.rs` (3 tests): mock-mode OAuth flow (register/authorize/PKCE/token/
  refresh) over streamable-HTTP, JWKS accept/reject cases, remote tool merge/hide/proxy and
  bearer-token forwarding.

## License

Licensed under the [Apache License, Version 2.0](LICENSE).

This crate is an unofficial Rust port of [dremio/dremio-mcp](https://github.com/dremio/dremio-mcp)
(Copyright 2025 Dremio Corporation, Apache-2.0). Tool descriptions, input schemas and many
behaviours are derived from the original implementation; see [NOTICE](NOTICE) for attribution.
Dremio is a trademark of Dremio Corporation; this project is not affiliated with or endorsed by
Dremio Corporation.
