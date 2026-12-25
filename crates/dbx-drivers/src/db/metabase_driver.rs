//! Metabase driver: SQL against one Metabase database through Metabase's MCP
//! server (`execute_sql` tool over MCP streamable HTTP).
//!
//! Connection fields: `host` = Metabase site URL (the full MCP URL is also
//! accepted), `external_config.databaseId` = Metabase database id, `password`
//! = the [`MetabaseTokenSet`] JSON written by the sign-in flow.
//!
//! Only MySQL-engine databases are supported: metadata is read from
//! `information_schema` because Metabase's own `metabase://` listings stop at 25
//! items. Metabase caps native results at its default row limit (2000) and the
//! response carries no truncation flag, so a full page is reported as
//! truncated.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use reqwest::{Client as HttpClient, StatusCode};
use serde_json::{json, Value};
use tokio::sync::Mutex;

use super::bi_gateway::{self, cell_string, excerpt, SchemaScope};
use super::{apply_http_proxy, http_client_builder, json_value_for_js, parse_proxy_url_params, with_connection_timeout};
use crate::metabase_oauth::{self, MetabaseTokenSet};
use crate::models::connection::ConnectionConfig;
use crate::types::{ColumnInfo, DatabaseInfo, IndexInfo, QueryResult, TableInfo};

const MCP_PROTOCOL_VERSION: &str = "2025-06-18";
const SESSION_HEADER: &str = "mcp-session-id";
/// Metabase's default row cap for native queries (`add-default-userland-constraints`).
const METABASE_DEFAULT_ROW_LIMIT: usize = 2_000;

#[derive(Clone)]
pub struct MetabaseClient {
    http: HttpClient,
    site_url: String,
    mcp_url: String,
    database_id: u64,
    tokens: Arc<Mutex<MetabaseTokenSet>>,
    session: Arc<Mutex<Option<McpSession>>>,
    next_id: Arc<AtomicU64>,
}

#[derive(Clone)]
struct McpSession {
    id: Option<String>,
    protocol_version: String,
}

impl std::fmt::Debug for MetabaseClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MetabaseClient")
            .field("site_url", &self.site_url)
            .field("database_id", &self.database_id)
            .field("tokens", &"<redacted>")
            .finish()
    }
}

enum RpcFailure {
    Unauthorized,
    SessionExpired,
    Other(String),
}

pub fn client_from_config(
    config: &ConnectionConfig,
    proxy: Option<reqwest::Proxy>,
    timeout: Duration,
) -> Result<MetabaseClient, String> {
    let site_url = metabase_oauth::normalize_site_url(&config.host)?;
    let database_id = bi_gateway::database_id_from_external_config(config.external_config.as_ref(), "Metabase")?;
    let tokens = MetabaseTokenSet::from_password(&config.password)?;
    let mcp_url = metabase_oauth::mcp_url(&site_url);
    let (explicit_proxy_url, explicit_no_proxy) = parse_proxy_url_params(config.url_params.as_deref());
    let builder = apply_http_proxy(
        http_client_builder(timeout),
        &mcp_url,
        proxy,
        explicit_proxy_url.as_deref(),
        explicit_no_proxy.as_deref(),
    )?;
    let http = builder.build().map_err(|error| format!("Failed to configure Metabase HTTP client: {error}"))?;
    Ok(MetabaseClient {
        http,
        site_url,
        mcp_url,
        database_id,
        tokens: Arc::new(Mutex::new(tokens)),
        session: Arc::new(Mutex::new(None)),
        next_id: Arc::new(AtomicU64::new(1)),
    })
}

pub async fn connect_with_proxy(
    config: &ConnectionConfig,
    proxy: Option<reqwest::Proxy>,
    timeout: Duration,
) -> Result<MetabaseClient, String> {
    let client = client_from_config(config, proxy, timeout)?;
    test_connection(&client, timeout).await?;
    Ok(client)
}

pub async fn test_connection(client: &MetabaseClient, timeout: Duration) -> Result<(), String> {
    with_connection_timeout("Metabase", timeout, async { client.current_schema().await.map(|_| ()) }).await
}

impl MetabaseClient {
    pub fn database_id(&self) -> u64 {
        self.database_id
    }

    /// The MySQL schema behind this Metabase database; shown as the single
    /// database node and used to qualify table names.
    pub async fn current_schema(&self) -> Result<String, String> {
        let result = self.run_sql("SELECT DATABASE() AS db").await.map_err(|error| {
            format!(
                "Metabase database {} could not run a MySQL query (only MySQL-engine databases are supported, and native query permission is required): {error}",
                self.database_id
            )
        })?;
        result
            .rows
            .first()
            .and_then(|row| row.first())
            .and_then(cell_string)
            .filter(|name| !name.is_empty())
            .ok_or_else(|| format!("Metabase database {} has no default schema", self.database_id))
    }

    pub async fn execute_query(&self, sql: &str, max_rows: Option<usize>) -> Result<QueryResult, String> {
        bi_gateway::ensure_read_only(sql, "Metabase")?;
        let mut result = self.run_sql(sql).await?;
        if let Some(limit) = max_rows.filter(|limit| *limit > 0) {
            if result.rows.len() > limit {
                result.rows.truncate(limit);
                result.truncated = true;
            }
        }
        Ok(result)
    }

    pub async fn list_tables(&self) -> Result<Vec<TableInfo>, String> {
        Ok(bi_gateway::tables_from_result(&self.run_sql(&bi_gateway::list_tables_sql(SchemaScope::Current)).await?))
    }

    pub async fn get_columns(&self, table: &str) -> Result<Vec<ColumnInfo>, String> {
        let sql = bi_gateway::columns_sql(SchemaScope::Current, table);
        Ok(bi_gateway::columns_from_result(&self.run_sql(&sql).await?))
    }

    pub async fn list_indexes(&self, table: &str) -> Result<Vec<IndexInfo>, String> {
        let sql = bi_gateway::indexes_sql(SchemaScope::Current, table);
        Ok(bi_gateway::indexes_from_result(&self.run_sql(&sql).await?))
    }

    pub async fn table_ddl(&self, table: &str) -> Result<String, String> {
        let result = self.run_sql(&bi_gateway::table_ddl_sql(SchemaScope::Current, table)).await?;
        bi_gateway::ddl_from_result(&result, table).map_err(|error| format!("Metabase: {error}"))
    }

    async fn run_sql(&self, sql: &str) -> Result<QueryResult, String> {
        let started = Instant::now();
        let payload = self.call_tool("execute_sql", json!({ "database_id": self.database_id, "sql": sql })).await?;
        parse_execute_sql_result(payload, started.elapsed().as_millis())
    }

    async fn call_tool(&self, name: &str, arguments: Value) -> Result<Value, String> {
        let params = json!({ "name": name, "arguments": arguments });
        let mut refreshed = false;
        let mut reinitialized = false;
        loop {
            match self.request_in_session("tools/call", params.clone()).await {
                Ok(result) => return tool_result_payload(result),
                Err(RpcFailure::Unauthorized) if !refreshed => {
                    refreshed = true;
                    self.refresh_tokens().await?;
                    *self.session.lock().await = None;
                }
                Err(RpcFailure::SessionExpired) if !reinitialized => {
                    reinitialized = true;
                    *self.session.lock().await = None;
                }
                Err(RpcFailure::Unauthorized) => {
                    return Err("Metabase rejected the sign-in. Sign in with Metabase again.".into());
                }
                Err(RpcFailure::SessionExpired) => return Err("Metabase MCP session expired".into()),
                Err(RpcFailure::Other(message)) => return Err(message),
            }
        }
    }

    async fn request_in_session(&self, method: &str, params: Value) -> Result<Value, RpcFailure> {
        if self.tokens.lock().await.is_expired() {
            self.refresh_tokens().await.map_err(RpcFailure::Other)?;
        }
        let session = self.ensure_session().await?;
        self.rpc(method, params, Some(&session)).await.map(|(value, _)| value)
    }

    async fn ensure_session(&self) -> Result<McpSession, RpcFailure> {
        let mut guard = self.session.lock().await;
        if let Some(session) = guard.as_ref() {
            return Ok(session.clone());
        }
        let params = json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": { "name": "dbx", "version": env!("CARGO_PKG_VERSION") },
        });
        let (result, session_id) = self.rpc("initialize", params, None).await?;
        let protocol_version =
            result.get("protocolVersion").and_then(Value::as_str).unwrap_or(MCP_PROTOCOL_VERSION).to_string();
        let session = McpSession { id: session_id, protocol_version };
        self.notify("notifications/initialized", &session).await?;
        *guard = Some(session.clone());
        Ok(session)
    }

    async fn refresh_tokens(&self) -> Result<(), String> {
        let mut tokens = self.tokens.lock().await;
        *tokens = metabase_oauth::refresh(&self.site_url, &tokens).await?;
        Ok(())
    }

    fn post(&self, body: &Value, session: Option<&McpSession>, access_token: &str) -> reqwest::RequestBuilder {
        let mut request = self
            .http
            .post(&self.mcp_url)
            .bearer_auth(access_token)
            .header(reqwest::header::ACCEPT, "application/json, text/event-stream")
            .json(body);
        if let Some(session) = session {
            request = request.header("mcp-protocol-version", &session.protocol_version);
            if let Some(id) = &session.id {
                request = request.header(SESSION_HEADER, id);
            }
        }
        request
    }

    async fn notify(&self, method: &str, session: &McpSession) -> Result<(), RpcFailure> {
        let access_token = self.tokens.lock().await.access_token.clone();
        let body = json!({ "jsonrpc": "2.0", "method": method });
        let response = self
            .post(&body, Some(session), &access_token)
            .send()
            .await
            .map_err(|error| RpcFailure::Other(format!("Metabase MCP request failed: {error}")))?;
        classify_status(response.status(), "")?;
        Ok(())
    }

    /// One JSON-RPC request; returns the `result` and the session id header.
    async fn rpc(
        &self,
        method: &str,
        params: Value,
        session: Option<&McpSession>,
    ) -> Result<(Value, Option<String>), RpcFailure> {
        let access_token = self.tokens.lock().await.access_token.clone();
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let body = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        let response = self
            .post(&body, session, &access_token)
            .send()
            .await
            .map_err(|error| RpcFailure::Other(format!("Metabase MCP request failed: {error}")))?;
        let status = response.status();
        let session_id = response
            .headers()
            .get(SESSION_HEADER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string)
            .or_else(|| session.and_then(|session| session.id.clone()));
        let is_event_stream = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("text/event-stream"));
        let text = response
            .text()
            .await
            .map_err(|error| RpcFailure::Other(format!("Metabase MCP response read failed: {error}")))?;
        classify_status(status, &text)?;
        let message = if is_event_stream { find_sse_response(&text, id) } else { serde_json::from_str(&text).ok() }
            .ok_or_else(|| RpcFailure::Other(format!("Metabase MCP returned an unreadable response: {}", excerpt(&text))))?;
        if let Some(error) = message.get("error") {
            let text = error.get("message").and_then(Value::as_str).unwrap_or("unknown error");
            if text.eq_ignore_ascii_case("Authentication required") {
                return Err(RpcFailure::Unauthorized);
            }
            return Err(RpcFailure::Other(format!("Metabase MCP error: {text}")));
        }
        Ok((message.get("result").cloned().unwrap_or(Value::Null), session_id))
    }
}

fn classify_status(status: StatusCode, body: &str) -> Result<(), RpcFailure> {
    match status {
        status if status.is_success() => Ok(()),
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN if body.contains("Authentication required") || status == StatusCode::UNAUTHORIZED => {
            Err(RpcFailure::Unauthorized)
        }
        StatusCode::NOT_FOUND => Err(RpcFailure::SessionExpired),
        status => Err(RpcFailure::Other(format!("Metabase MCP returned HTTP {status}: {}", excerpt(body)))),
    }
}

/// Picks the JSON-RPC response with `id` out of an SSE body.
fn find_sse_response(body: &str, id: u64) -> Option<Value> {
    let mut data = String::new();
    let mut found = None;
    let mut flush = |data: &mut String| {
        if !data.is_empty() {
            if let Ok(value) = serde_json::from_str::<Value>(data) {
                if value.get("id").and_then(Value::as_u64) == Some(id) {
                    found = Some(value);
                }
            }
            data.clear();
        }
    };
    for line in body.lines() {
        if line.is_empty() {
            flush(&mut data);
        } else if let Some(rest) = line.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(rest.strip_prefix(' ').unwrap_or(rest));
        }
    }
    flush(&mut data);
    found
}

/// Unwraps a `tools/call` result: `structuredContent` when present, else the
/// first text block parsed as JSON.
fn tool_result_payload(result: Value) -> Result<Value, String> {
    let text = result
        .get("content")
        .and_then(Value::as_array)
        .and_then(|blocks| blocks.iter().find_map(|block| block.get("text").and_then(Value::as_str)))
        .map(str::to_string);
    if result.get("isError").and_then(Value::as_bool) == Some(true) {
        return Err(format!("Metabase: {}", text.unwrap_or_else(|| "tool call failed".into())));
    }
    if let Some(structured) = result.get("structuredContent").filter(|value| !value.is_null()) {
        return Ok(structured.clone());
    }
    let text = text.ok_or_else(|| "Metabase returned an empty tool result".to_string())?;
    serde_json::from_str(&text).map_err(|_| format!("Metabase: {}", excerpt(&text)))
}

fn parse_execute_sql_result(payload: Value, elapsed_ms: u128) -> Result<QueryResult, String> {
    let status = payload.get("status").and_then(Value::as_str).unwrap_or("completed");
    if !status.eq_ignore_ascii_case("completed") {
        let error = payload
            .get("error")
            .and_then(|error| error.as_str().map(str::to_string).or_else(|| Some(error.to_string())))
            .unwrap_or_else(|| format!("query {status}"));
        return Err(format!("Metabase: {error}"));
    }
    let data = payload.get("data").ok_or_else(|| format!("Metabase returned no data: {}", excerpt(&payload.to_string())))?;
    let cols = data.get("cols").and_then(Value::as_array).cloned().unwrap_or_default();
    let columns: Vec<String> = cols
        .iter()
        .map(|col| col.get("name").and_then(Value::as_str).unwrap_or_default().to_string())
        .collect();
    let column_types: Vec<String> = cols
        .iter()
        .map(|col| col.get("database_type").and_then(Value::as_str).unwrap_or_default().to_string())
        .collect();
    let rows: Vec<Vec<Value>> = data
        .get("rows")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .map(|row| row.as_array().cloned().unwrap_or_default().into_iter().map(json_value_for_js).collect())
                .collect()
        })
        .unwrap_or_default();
    let truncated = rows.len() >= METABASE_DEFAULT_ROW_LIMIT;
    let execution_time_ms =
        payload.get("running_time").and_then(Value::as_u64).map(u128::from).unwrap_or(elapsed_ms);
    Ok(bi_gateway::query_result(columns, column_types, rows, execution_time_ms, truncated))
}

pub async fn list_databases(client: &MetabaseClient) -> Result<Vec<DatabaseInfo>, String> {
    let name = client.current_schema().await?;
    Ok(vec![DatabaseInfo { name, ..Default::default() }])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_body_yields_matching_response() {
        let body = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}\n\n\
                    event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{\"ok\":true}}\n\n";
        let value = find_sse_response(body, 7).unwrap();
        assert_eq!(value["result"]["ok"], json!(true));
        assert!(find_sse_response(body, 8).is_none());
    }

    #[test]
    fn tool_result_prefers_structured_content_then_text_json() {
        let structured = json!({ "content": [{ "type": "text", "text": "ignored" }], "structuredContent": { "a": 1 } });
        assert_eq!(tool_result_payload(structured).unwrap(), json!({ "a": 1 }));
        let text = json!({ "content": [{ "type": "text", "text": "{\"b\":2}" }] });
        assert_eq!(tool_result_payload(text).unwrap(), json!({ "b": 2 }));
        let error = json!({ "isError": true, "content": [{ "type": "text", "text": "Table not found" }] });
        assert!(tool_result_payload(error).unwrap_err().contains("Table not found"));
    }

    #[test]
    fn execute_sql_payload_maps_to_query_result() {
        let payload = json!({
            "status": "completed",
            "running_time": 12,
            "data": {
                "cols": [{ "name": "x", "database_type": "BIGINT" }, { "name": "s", "database_type": "VARCHAR" }],
                "rows": [[1, "a"], [2, null]],
            },
        });
        let result = parse_execute_sql_result(payload, 99).unwrap();
        assert_eq!(result.columns, vec!["x", "s"]);
        assert_eq!(result.column_types, vec!["BIGINT", "VARCHAR"]);
        assert_eq!(result.rows.len(), 2);
        assert_eq!(result.execution_time_ms, 12);
        assert!(!result.truncated);

        let failed = json!({ "status": "failed", "error": "Unknown column 'y'" });
        assert!(parse_execute_sql_result(failed, 0).unwrap_err().contains("Unknown column"));
    }

    #[test]
    fn full_metabase_page_is_reported_as_truncated() {
        let rows: Vec<Value> = (0..METABASE_DEFAULT_ROW_LIMIT).map(|i| json!([i])).collect();
        let payload = json!({ "status": "completed", "data": { "cols": [{ "name": "i" }], "rows": rows } });
        assert!(parse_execute_sql_result(payload, 0).unwrap().truncated);
    }

}
