# mssql-mcp

MCP server for Microsoft SQL Server. Read-only by default; supports stdio and authenticated Streamable HTTP.

## 1. Install

| Source | Command |
| --- | --- |
| Source (Rust 1.88+) | `cargo install --path . --locked` |
| [crates.io](https://crates.io/crates/mssql-mcp) | `cargo install mssql-mcp --locked` |
| Docker | [Run with Compose](#docker) |

## 2. Configure

Use flags or environment variables. Secrets are environment-only.

| Variable | Flag | Values | Default |
| --- | --- | --- | --- |
| `MSSQL_HOST` | `--host` | SQL Server hostname or IP | required |
| `MSSQL_DATABASE` | `--database` | database name | required |
| `MSSQL_AUTH` | `--auth` | `sql`, `windows`, `ntlm` | detected from `MSSQL_USER` |
| `MSSQL_USER` | — | login, or `DOMAIN\user` for `ntlm`; not used by `windows` | required for `sql` and `ntlm` |
| `MSSQL_PASSWORD` | — | login password; environment only | required for `sql` and `ntlm` |
| `MSSQL_PORT` | `--port` | 1–65535; the instance's TCP port | `1433` |
| `MSSQL_MODE` | `--mode` | `read`, `write`, `both` | `read` |
| `MSSQL_MCP_YOLO` | `--yolo` | `true` skips the mutation approval prompt (dangerous) | `false` |
| `MSSQL_MCP_TRANSPORT` | `--transport` | `stdio`, `http` | `stdio` |
| `MSSQL_MCP_HTTP_LISTEN` | `--http-listen` | `IP:port` | `127.0.0.1:8765` |
| `MSSQL_MCP_TOKEN` | — | 32–128 of `A–Z a–z 0–9 - _`; HTTP only | required for `http` |
| `MSSQL_TIMEOUT_SECONDS` | `--timeout-seconds` | 1–300, per operation | `15` |
| `MSSQL_TRUST_SERVER_CERTIFICATE` | `--trust-server-certificate` | `true` skips certificate checks (development only) | `false` |

**Authentication.** `sql` uses an unqualified login and password. `ntlm` uses `DOMAIN\user` and a password. `windows` uses the current Windows identity without SQL credentials and is unavailable on Linux or Docker. Without `--auth`, a backslash in `MSSQL_USER` selects `ntlm`; otherwise the default is `sql`. Explicit modes reject incompatible credentials without falling back.

**TLS.** Use the hostname in the server certificate. The server verifies certificates against the system trust store by default.

**Access.** `read` exposes the read tools; `write` exposes `insert_row`, `update_rows`, `delete_rows`, `query`, and `explore_schema`; `both` exposes all 15. Updates and deletes require filters and roll back above 100 rows. Mutations and `query` require a human approval that the server obtains itself, before connecting. On stdio the server asks the client for its native MCP form prompt, with no extra server configuration; the host must actually render the claimed channel; the client's form capability is read from its `initialize` handshake or from the per-request client capabilities `_meta` that a 2026-07-28 client sends instead, and a client that claims neither is refused with `approval_unavailable`. A connection that negotiated 2026-07-28 or later is asked inside the `tools/call` result — `resultType: input_required` with an opaque `requestState` — because that revision dropped server-to-client requests. HTTP never offers the prompt. `--yolo` skips the question and is audited. An approval is never a tool argument. Grant the login only the SQL Server permissions it needs.

Validate without connecting: `mssql-mcp --check-config`. All flags: `mssql-mcp --help`.

## 3. Start the server

### Native, shared over HTTP

Start one daemon and point every client at it:

```sh
export MSSQL_HOST=sql.example.com MSSQL_DATABASE=Inventory MSSQL_USER=mcp_reader
export MSSQL_PASSWORD="$(cat /run/secrets/sql-password)"
export MSSQL_MCP_TOKEN="$(openssl rand -hex 32)"
mssql-mcp --transport http
```

Send `Authorization: Bearer $MSSQL_MCP_TOKEN` with every request to `http://127.0.0.1:8765/mcp`. Keep the endpoint on loopback: foreign `Host` and `Origin` headers are rejected. Do not add CORS or a reverse proxy.

Clients share one SQL identity, mode, and four concurrent database slots. Each tool call opens its own SQL connection. Use another port for a different identity or mode. HTTP is stateless and never offers the native approval prompt, so HTTP mutations require the explicit `--yolo` bypass; see [human approval for mutations](#human-approval-for-mutations).

### Native, one client over stdio

Default transport. Each client entry starts its own process, so stdio is not shared:

```json
{
  "mcpServers": {
    "sql-server": {
      "command": "mssql-mcp",
      "env": {
        "MSSQL_HOST": "sql.example.com",
        "MSSQL_DATABASE": "Inventory",
        "MSSQL_USER": "mcp_reader",
        "MSSQL_MODE": "read"
      }
    }
  }
}
```

### Docker

Compose runs one non-root service with a read-only filesystem, no Linux capabilities, and no new privileges. It reads settings from the shell or `./.env`:

```sh
export MSSQL_HOST=sql.example.com MSSQL_DATABASE=Inventory MSSQL_USER=mcp_reader
export MSSQL_PASSWORD="$(cat /run/secrets/sql-password)"
export MSSQL_MCP_TOKEN="$(openssl rand -hex 32)"

docker compose config --quiet     # validate interpolation, build nothing
docker compose up -d --build      # build and start
docker compose logs -f mssql-mcp  # follow JSON audit lines on stderr
docker compose down               # stop and remove
```

The container listens on `0.0.0.0:8765` and publishes only `127.0.0.1:8765`. Use an `MSSQL_HOST` reachable from the container; `localhost` means the container itself.

Rebuild with `docker compose up -d --build`. To bypass the build cache, run `docker compose build --no-cache` first.

Keep `.env` untracked. Docker users can inspect runtime secrets; the image and build context do not include them. The bearer token is not OAuth, and the image does not terminate TLS. Keep the published port on loopback.

## 4. Connect clients

Launch every client with the **same `MSSQL_MCP_TOKEN`** and replace any existing stdio entry for this server.

### Claude Code

Add to the project's `.mcp.json`, then approve the server when Claude Code prompts:

```json
{
  "mcpServers": {
    "sql-server": {
      "type": "http",
      "url": "http://127.0.0.1:8765/mcp",
      "headers": { "Authorization": "Bearer ${MSSQL_MCP_TOKEN}" }
    }
  }
}
```

Check it with `claude mcp get sql-server`.

### Codex

Add to `~/.codex/config.toml`, then run `/mcp` in Codex:

```toml
[mcp_servers.sql-server]
url = "http://127.0.0.1:8765/mcp"
bearer_token_env_var = "MSSQL_MCP_TOKEN"
```

### Pi

```sh
pi mcp add sql-server --url http://127.0.0.1:8765/mcp --bearer-token-env-var MSSQL_MCP_TOKEN
```

Pi reads the token from its own environment and expands `${VAR}` in `mcp.json`, so keep the secret there rather than in the entry.

### OpenCode

Under `mcp.servers` in `opencode.jsonc` (V2):

```jsonc
{
  "$schema": "https://opencode.ai/config.json",
  "mcp": {
    "servers": {
      "sql-server": {
        "type": "remote",
        "url": "http://127.0.0.1:8765/mcp",
        "oauth": false,
        "headers": { "Authorization": "Bearer {env:MSSQL_MCP_TOKEN}" }
      }
    }
  }
}
```

Older releases put the entry directly under `mcp`. `oauth: false` is required because the endpoint uses a static bearer header.

### Other ACP hosts

Use the HTTP daemon if the ACP host's agent or adapter supports Streamable HTTP MCP. Otherwise, run one stdio process per client.

## Tools

| Tool | Arguments | Returns |
| --- | --- | --- |
| `list_tables` | `schema?`, `offset?` | `schema`, `name`, `type`, `object_id` per table or view, 100 per page |
| `describe_table` | `table`, `offset?` | Column name, declared and base types, maximum length, precision, scale, nullability and ordinal |
| `select_rows` | `table`, `columns`, `filters?`, `order_by?`, `limit?`, `offset?` | `columns`, `rows`, `truncated` |
| `insert_row` | `table`, `values` | `affected_rows`, or `approval_unavailable` |
| `update_rows` | `table`, `values`, `filters` | `affected_rows`, or `approval_unavailable` |
| `delete_rows` | `table`, `filters` | `affected_rows`, or `approval_unavailable` |
| `query` | `sql`, `limit?` | `columns`, `rows`, `truncated` for one result set, `executed`, or `approval_unavailable` |
| `explore_schema` | `schema?`, `include?`, `definition?` | `tree`, `truncated` |
| `schema_map` | `schema?`, `include?`, `table?`, `offset?`, `limit?` | Paged `entries`: schemas, objects, columns, keys, indexes and routine parameters |
| `object_dependencies` | `object`, `offset?`, `limit?` | Paged `edges` from SQL expressions and foreign keys, incoming and outgoing |
| `routine_definition` | `object`, `offset?`, `limit?` | One `sys.sql_modules` definition, paged by character, with its total length |
| `dependency_columns` | `object`, `column_hint?`, `offset?`, `limit?` | Paged referenced objects and their columns, optionally filtered by a literal column-name fragment |
| `search_objects` | `query`, `schema?`, `include?`, `offset?`, `limit?` | Paged `hits` by literal name fragment; `include` accepts `objects` or `columns` |
| `table_stats` | `table`, `offset?`, `limit?` | Approximate row count and base storage, plus index sizes paged by `next_index_offset` |
| `sample_rows` | `table`, `limit?` | Up to 25 rows, default 5, using the first 64 columns in catalog order |

`table` and `object` are `{"schema": "dbo", "name": "Products"}`; the schema defaults to `dbo`. `describe_table` reports `object_not_found` for missing or invisible objects and gives character lengths for character types (`-1` means `max`). Filters are equality checks combined with `AND`, with `null` matching SQL `NULL`.

`select_rows` accepts 1–64 column names and returns 25 rows by default (maximum 100). Values are text, including uppercase hex for binary and serialized XML; each cell is capped at 1,024 UTF-16 units. `truncated` means more rows exist or a returned value was clipped. Use a unique `order_by` for stable pagination. `sample_rows` is unordered; a table wider than 64 columns sets `columns_omitted` and `truncated`.

`insert_row` binds numeric JSON values as numbers. SQL Server can implicitly convert them into text columns; pass a JSON string when the exact text matters. A mutation that hits the 100-row rollback guard returns `affected_rows: -1` with `mutation_outcome: rolled_back`.

`query` sends one T-SQL batch unchanged. SQL Server permissions are the boundary: the batch can reach other databases and has no affected-row cap. Approval shows the exact SQL unless `--yolo` is set.

- **One result set:** Up to 100 rows (`limit` can lower it), 16 columns, and 1,024 UTF-16 units per cell. Cuts set `truncated`.
- **No result set:** Returns `executed: true`.
- **Multiple result sets:** Returns `unrecognized_result` without a mutation outcome.

Check the database before retrying a failed batch: earlier statements may have committed.

## Human approval for mutations

Unless the operator enables `--yolo`, mutations and `query` require an explicit confirmation from the connected client. On stdio the server asks the client for its native form prompt, with **no extra server configuration**; the host must actually render the claimed channel; on a connection that negotiated 2026-07-28 or later it asks through the tool result instead, which the client answers by retrying the call. A client that offers no prompt refuses before opening a connection with `code: approval_unavailable` and `mutation_outcome: not_attempted`. The refusal offers no token and no decision argument: an approval is never a tool argument, and the client must keep protocol-level replies out of model control.

### Client capability resolution

Channel selection uses protocol and capability claims, never client names. Legacy sessions use only the original negotiated handshake; conflicting request versions are refused. Revisions before 2025-06-18 have no elicitation channel. On 2026-07-28 connections the claim must come from each request. Both `elicitation: {"form": {}}` and `elicitation: {}` declare form support ([MCP elicitation capabilities](https://modelcontextprotocol.io/specification/2026-07-28/client/elicitation#capabilities)). URL-only elicitation is not a form channel. Unknown protocol or no applicable form claim fails closed. A decline is final: the server never retries it through another channel.

The following host observations were supplied for this change; they are not new end-to-end verification:

| Host | Observed behavior | Server outcome |
| --- | --- | --- |
| OpenCode 2.4.2 | 2026-07-28, native multi-round form without config | `input_required` round |
| Codex CLI 0.172 | 2025-06-18, advertises form, declines pushed elicitation; TUI behind a host feature flag | Pushed form; decline means `approval_denied` |
| Pi 1.7.0 | No elicitation support | `approval_unavailable` |
| Claude Code | Supports native elicitation; [current stdio clients can also negotiate 2026-07-28](https://code.claude.com/docs/en/mcp#mcp-client-runtimes) | Pushed form on legacy; round on modern with a form claim |
| Google Antigravity | 2026-07-28 reported; form claim and rendering unverified | Round if the request claims form; otherwise unavailable |

The server cannot enable a host's hidden UI or manufacture a human channel where none exists. Unlisted clients follow exactly the same policy. Capability claims establish only a possible channel, not that a human saw the question.

### The native prompt on stdio

On the stdio transport the server obtains a native MCP form elicitation for each prepared operation, with no extra server flag: a table mutation names the tool, the escaped target schema and table, the exact JSON-typed values it writes and the exact equality-filter values it matches (filters are joined with `AND`, and JSON null means SQL NULL); `query` shows the exact batch. The installed host must display that form to the human and keep it out of logs, transcripts visible to the model, and tool results; the server never copies values or filters into audit lines or error messages. The 2026-07-28 channel is the one exception to the tool-result rule, because the question travels in the result itself: it names only what that call already supplied, and a host must still render it for the human instead of treating it as data for the model. The call runs only when all of these hold:

1. The server runs the stdio transport.
2. The client claimed native form elicitation, in its `initialize` handshake for a legacy session, or in the `io.modelcontextprotocol/clientCapabilities` field of each request's own `_meta` for 2026-07-28 or later. These sources are not merged; an unknown protocol or a missing claim for that era is unavailable.
3. The human answered that question with an explicit confirmation.

The question reaches the client over one of two channels, decided by the protocol version the connection negotiated, and the answer decides the call the same way on both:

- **Older than 2026-07-28:** the server sends a server-to-client `elicitation/create` request and the client answers it. That request declares the connection's negotiated protocol version in its `_meta` (`io.modelcontextprotocol/protocolVersion`), so a strict client that only serves requests belonging to its own era still accepts it.
- **2026-07-28 or later:** that revision removed server-to-client requests from `tools/call`, so the server answers the call itself and the client retries it. See below.

### Multi Round-Trip Requests on 2026-07-28

A connection that negotiated 2026-07-28 or later gets no server-to-client request, which it would drop. Instead the `tools/call` result is an `input_required` continuation:

```json
{"resultType":"input_required",
 "inputRequests":{"approval-<hex>":{"method":"elicitation/create",
   "params":{"mode":"form","message":"Approve …","requestedSchema":{"type":"object","properties":{"confirm":{"type":"boolean"}},"required":["confirm"]}}}},
 "requestState":"<opaque>"}
```

The client shows that form, then retries the same call with the answer under the same key and the state echoed verbatim:

```json
{"name":"update_rows","arguments":{…},"requestState":"<opaque>",
 "inputResponses":{"approval-<hex>":{"action":"accept","content":{"confirm":true}}}}
```

The state is an opaque 256-bit handle held server-side, bound to that tool and those canonical arguments, answerable once, and expiring with the same 120 s window as the prompt. A connection holds at most 64 unanswered rounds; when that cap is reached after expired rounds are dropped, a new mutation is refused with `approval_unavailable` instead of growing the store. An unknown, expired, reused or differently bound state, an answer under another key, extra answers, a decline, a cancel, `accept` without `content.confirm: true`, or a missing answer all refuse with `approval_denied` and `mutation_outcome: not_attempted`; nothing reaches SQL Server. A host that renders both buttons as `action: "accept"` — opencode 2.4.2 does — therefore cannot approve a refusal, because only the typed `confirm` value decides. A retry for the matching operation that withdraws its form claim consumes the state and returns `approval_unavailable`. The pending round itself runs nothing and records no `tool_call` line; the retry records the decision.

Declining, cancelling, an empty answer, a timeout or a transport failure refuses with `approval_denied` or `approval_unavailable`; nothing reaches SQL Server. A capability claim alone is not authorization: the server asks only when the client claims form elicitation in one of those two places, and a refusal to answer never runs the statement.

The protocol cannot attest that a host handed its prompt to a human: a host can claim elicitation and answer its own question. Use a client that isolates that confirmation from the model, and prefer `--yolo` on a disposable database over a client you do not trust to ask. The same limit is sharper on this channel: the state travels inside the tool result, so a host that forwards round fields to the model hands it the retry, and the model can approve its own call with `inputResponses` and that state without any human seeing the question. Approval here is only as strong as the host's isolation of the retry.

### HTTP

The HTTP transport is stateless: there is no per-client connection to prompt, so it never offers native approval. HTTP mutations require the explicit `--yolo` bypass.

### Explicit bypass

`--yolo` (or `MSSQL_MCP_YOLO=true`) skips the approval question and is audited as `yolo`. It never widens `read`: a read-mode process lists no mutation tool and refuses it before the gate. Use it only for a disposable or otherwise protected database.

## Reading the catalog

- **`explore_schema`:** Returns one indented `tree` in every mode. Filter by `schema` or `include` (`tables`, `views`, `procedures`, `functions`; all by default). Use `definition: true` to include procedure and function bodies. Cuts set `truncated` and end the tree with `… truncated`.
- **`schema_map`:** Returns records with stable IDs. Foreign keys name both endpoints and list column pairs in order. Follow `next_offset` until `null`; `truncated` flags clipped expressions, not missing pages. Table counts come from partition metadata, not `COUNT(*)`.
- **`routine_definition`:** Pages a procedure, function, view, or trigger body in UTF-16 units. `limit` defaults to 8,000 and caps at 20,000. `definition_length` is the total length. Follow `next_offset` until `null` and join the pages. A NULL body returns `definition_unavailable`.
- **`dependency_columns`:** Lists referenced objects and their columns. `column_hint` matches a literal fragment; omit it for all columns. Objects with no matches still appear with `matching_column_count: 0`. Unresolved or cross-database objects have a null `object_id` and no readable columns. Follow `next_offset` until `null`.

`object_dependencies` includes unresolved SQL references. Without `VIEW DEFINITION`, SQL Server can hide definitions and dependency rows.

## Export a schema map without MCP

```sh
mssql-mcp map --format html --out /tmp/sales-schema.html --schema Sales
mssql-mcp map --format json --out /tmp/sales-schema.json --schema Sales
```

Use the server's SQL flags or `MSSQL_*` settings. `map` reads the catalog directly without MCP, a bearer token, or database writes. Omit `--schema` for all visible schemas. See `mssql-mcp map --help`.

HTML shows relationships offline; dashed boxes mark tables outside the selected schema. JSON lists catalog entries and flags clipped expressions. Neither format overwrites an existing file.

## Audit and errors

JSON Lines on stderr, stdout reserved for MCP. One `tool_call` record per handled call, plus `startup` and `shutdown`:

```json
{"ts":1795707647283,"event":"startup","mode":"read","auth":"sql","tls_verify":true}
{"ts":1795707647289,"event":"tool_call","tool":"select_rows","mode":"read","status":"error","code":"connection_failed","duration_ms":1,"scope":{"schema":"dbo","table":"Items"}}
{"ts":1795707647289,"event":"shutdown","status":"ok"}
```

- **Tool calls:** Record tool, mode, status, error code, duration, validated `scope`, and bounded counters (`rows`, `affected_rows`, `truncated`). `query` has no validated `scope`.
- **Approval:** Mutations and `query` reaching the approval gate record `approval` as `yolo`, `granted`, `denied`, or `unavailable`. Read tools omit the field.
- **Privacy:** Logs omit SQL text, values, credentials, host names, result rows, and raw driver messages. Validated schema and table names can appear. Capture the log with your client or supervisor; it is not tamper-proof.

Tool errors return `isError`, readable `content[0].text`, and `structuredContent` with `code`, `message`, `action`, `retryable`, and `mutation_outcome` when known. SQL Server rejections include `sql_error: {number, severity, message}`. Sensitive diagnostics and error text are not relayed.

| `code` | Cause | `mutation_outcome` |
| --- | --- | --- |
| `mode_unavailable` | tool disabled by `MSSQL_MODE` | `not_attempted` |
| `invalid_arguments` | arguments do not match the tool schema | `not_attempted` |
| `invalid_input` | a validated field was rejected | `not_attempted` |
| `object_not_found` | a requested catalog object is missing or not visible | omitted |
| `definition_unavailable` | `sys.sql_modules.definition` is NULL, or the login lacks `VIEW DEFINITION` | omitted |
| `approval_denied` | the human declined or cancelled, the prompt timed out, the answer was not an explicit confirmation, or a retried `requestState` was unknown, expired, reused or bound to another call | `not_attempted` |
| `approval_unavailable` | no human approval prompt is available: the HTTP transport, a client without the form capability, or a failed prompt | `not_attempted` |
| `database_busy` | four operations already active | `not_attempted` |
| `connection_failed` | TCP, TLS or login failed before any statement | `not_attempted` |
| `authentication_unavailable` | mode missing from this build or platform | `not_attempted` |
| `query_failed` | SQL Server rejected the statement | `rolled_back` after confirming a generated mutation did not commit; omitted otherwise |
| `query_failed` | connection or driver failed during execution | `unknown` |
| `timeout` | the operation deadline elapsed | `unknown` |
| `unrecognized_result` | unexpected result shape from the driver or the catalog reader | omitted |
| `mutation_rolled_back` | more than 100 rows would change | `rolled_back` |

Only `database_busy` is `retryable`. If `mutation_outcome` is `unknown`, check the database before retrying. An unknown tool returns JSON-RPC `-32601` with `data.code: "unknown_tool"`.

## License

Apache-2.0. See [LICENSE](LICENSE).

## Working with an agent

- **Explore data:** `explore_schema` → `describe_table` → `sample_rows` or a sorted `select_rows`. Use `search_objects` for partial names and `schema_map` for the full catalog.
- **Trace a routine:** `routine_definition` → `object_dependencies` → `dependency_columns`. Use a `column_hint` such as `CreadoEn` to find matching columns on referenced objects.
- **Run raw SQL:** Use `query` only when structured tools cannot express the operation. It requires a trusted human approval or the explicit `--yolo` bypass.
