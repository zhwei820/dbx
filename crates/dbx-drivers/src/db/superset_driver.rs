//! Superset driver: SQL against one Superset database through the SQL Lab API
//! (`/api/v1/sqllab/execute/`), signed in with a Superset username/password
//! (`provider: db`).
//!
//! Connection fields: `host` = Superset site URL, `username` / `password` =
//! Superset account, optional `external_config.databaseId`. With a database id
//! its schemas are listed as DBX databases; without it every MySQL-engine
//! database the account can see is listed as `<database>/<schema>` nodes. The
//! node's schema is sent as the SQL Lab `schema`.
//!
//! Only MySQL-engine databases are supported (metadata comes from
//! `information_schema`). Queries run synchronously (`runAsync: false`); a
//! database Superset forces to run asynchronously is reported as unsupported.

use std::sync::Arc;
use std::time::{Duration, Instant};

use reqwest::{Client as HttpClient, Method, StatusCode};
use serde_json::{json, Value};
use tokio::sync::Mutex;

use super::bi_gateway::{self, cell_string, excerpt, DatabaseNode, SchemaScope};
use super::{apply_http_proxy, http_client_builder, json_value_for_js, parse_proxy_url_params, with_connection_timeout};
use crate::models::connection::ConnectionConfig;
use crate::types::{ColumnInfo, DatabaseInfo, IndexInfo, QueryResult, TableInfo};

const LOGIN_PATH: &str = "/api/v1/security/login";
const REFRESH_PATH: &str = "/api/v1/security/refresh";
const CSRF_PATH: &str = "/api/v1/security/csrf_token/";
const EXECUTE_PATH: &str = "/api/v1/sqllab/execute/";
/// Superset's `limitingFactor` values meaning rows were cut.
const LIMITED_FACTORS: [&str; 3] = ["QUERY", "DROPDOWN", "QUERY_AND_DROPDOWN"];
const SUPPORTED_BACKENDS: [&str; 2] = ["mysql", "mariadb"];
const DATABASE_PAGE_SIZE: usize = 100;

#[derive(Clone)]
pub struct SupersetClient {
    http: HttpClient,
    site_url: String,
    fixed_database_id: Option<u64>,
    nodes: Arc<Mutex<Option<Vec<DatabaseNode>>>>,
    username: String,
    password: String,
    session: Arc<Mutex<Option<SupersetSession>>>,
}

#[derive(Clone)]
struct SupersetSession {
    access_token: String,
    refresh_token: Option<String>,
    csrf_token: String,
}

impl std::fmt::Debug for SupersetClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SupersetClient")
            .field("site_url", &self.site_url)
            .field("fixed_database_id", &self.fixed_database_id)
            .field("username", &self.username)
            .finish()
    }
}

enum ApiFailure {
    Unauthorized(String),
    Other(String),
}

impl ApiFailure {
    fn into_message(self) -> String {
        match self {
            Self::Unauthorized(message) | Self::Other(message) => message,
        }
    }
}

pub fn client_from_config(
    config: &ConnectionConfig,
    proxy: Option<reqwest::Proxy>,
    timeout: Duration,
) -> Result<SupersetClient, String> {
    let site_url = normalize_site_url(&config.host)?;
    let fixed_database_id =
        bi_gateway::database_id_from_external_config(config.external_config.as_ref(), "Superset")?;
    if config.username.trim().is_empty() || config.password.is_empty() {
        return Err("Superset username and password are required".into());
    }
    let (explicit_proxy_url, explicit_no_proxy) = parse_proxy_url_params(config.url_params.as_deref());
    let builder = apply_http_proxy(
        http_client_builder(timeout).cookie_store(true),
        &site_url,
        proxy,
        explicit_proxy_url.as_deref(),
        explicit_no_proxy.as_deref(),
    )?;
    let http = builder.build().map_err(|error| format!("Failed to configure Superset HTTP client: {error}"))?;
    Ok(SupersetClient {
        http,
        site_url,
        fixed_database_id,
        nodes: Arc::new(Mutex::new(None)),
        username: config.username.trim().to_string(),
        password: config.password.clone(),
        session: Arc::new(Mutex::new(None)),
    })
}

pub async fn connect_with_proxy(
    config: &ConnectionConfig,
    proxy: Option<reqwest::Proxy>,
    timeout: Duration,
) -> Result<SupersetClient, String> {
    let client = client_from_config(config, proxy, timeout)?;
    test_connection(&client, timeout).await?;
    Ok(client)
}

pub async fn test_connection(client: &SupersetClient, timeout: Duration) -> Result<(), String> {
    with_connection_timeout("Superset", timeout, async {
        match client.fixed_database_id {
            Some(database_id) => client.run_sql(database_id, None, "SELECT 1", Some(1)).await.map(|_| ()).map_err(|error| {
                format!(
                    "Superset database {database_id} could not run a query (SQL Lab access to this database is required): {error}"
                )
            }),
            None => client.list_superset_databases(Some(1)).await.map(|_| ()),
        }
    })
    .await
}

fn normalize_site_url(raw: &str) -> Result<String, String> {
    let raw = raw.trim().trim_end_matches('/');
    if raw.is_empty() {
        return Err("Superset URL is required".into());
    }
    let url =
        if raw.starts_with("http://") || raw.starts_with("https://") { raw.to_string() } else { format!("https://{raw}") };
    let parsed = reqwest::Url::parse(&url).map_err(|error| format!("Superset URL is invalid: {error}"))?;
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err("Superset URL is missing a host".into());
    }
    Ok(url)
}

impl SupersetClient {
    /// Refetches the node list so new databases/schemas show up on a sidebar
    /// refresh. Schemas follow Superset's own allow-list and permissions.
    pub async fn list_databases(&self) -> Result<Vec<DatabaseInfo>, String> {
        let nodes = self.refresh_nodes().await?;
        Ok(nodes.into_iter().map(|node| DatabaseInfo { name: node.name, ..Default::default() }).collect())
    }

    pub async fn execute_query(
        &self,
        database: Option<&str>,
        sql: &str,
        max_rows: Option<usize>,
    ) -> Result<QueryResult, String> {
        bi_gateway::ensure_read_only(sql, "Superset")?;
        let (database_id, schema) = self.resolve(database).await?;
        self.run_sql(database_id, schema.as_deref(), sql, max_rows).await
    }

    pub async fn list_tables(&self, database: &str) -> Result<Vec<TableInfo>, String> {
        let (database_id, schema) = self.resolve(Some(database)).await?;
        let sql = bi_gateway::list_tables_sql(scope(&schema));
        Ok(bi_gateway::tables_from_result(&self.run_sql(database_id, schema.as_deref(), &sql, None).await?))
    }

    pub async fn get_columns(&self, database: &str, table: &str) -> Result<Vec<ColumnInfo>, String> {
        let (database_id, schema) = self.resolve(Some(database)).await?;
        let sql = bi_gateway::columns_sql(scope(&schema), table);
        Ok(bi_gateway::columns_from_result(&self.run_sql(database_id, schema.as_deref(), &sql, None).await?))
    }

    pub async fn list_indexes(&self, database: &str, table: &str) -> Result<Vec<IndexInfo>, String> {
        let (database_id, schema) = self.resolve(Some(database)).await?;
        let sql = bi_gateway::indexes_sql(scope(&schema), table);
        Ok(bi_gateway::indexes_from_result(&self.run_sql(database_id, schema.as_deref(), &sql, None).await?))
    }

    pub async fn table_ddl(&self, database: &str, table: &str) -> Result<String, String> {
        let (database_id, schema) = self.resolve(Some(database)).await?;
        let sql = bi_gateway::table_ddl_sql(scope(&schema), table);
        let result = self.run_sql(database_id, schema.as_deref(), &sql, None).await?;
        bi_gateway::ddl_from_result(&result, table).map_err(|error| format!("Superset: {error}"))
    }

    async fn schemas(&self, database_id: u64) -> Result<Vec<String>, String> {
        let value = self.api(Method::GET, &format!("/api/v1/database/{database_id}/schemas/"), None).await?;
        Ok(value
            .get("result")
            .and_then(Value::as_array)
            .map(|schemas| schemas.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default())
    }

    /// `(id, name)` of the MySQL-engine databases the account can see; `limit`
    /// stops after the first page of that size (connection test).
    async fn list_superset_databases(&self, limit: Option<usize>) -> Result<Vec<(u64, String)>, String> {
        let page_size = limit.unwrap_or(DATABASE_PAGE_SIZE);
        let mut databases = Vec::new();
        for page in 0.. {
            let path = format!("/api/v1/database/?q=(page:{page},page_size:{page_size})");
            let value = self.api(Method::GET, &path, None).await?;
            let items = value.get("result").and_then(Value::as_array).cloned().unwrap_or_default();
            let count = value.get("count").and_then(Value::as_u64).unwrap_or(0) as usize;
            databases.extend(items.iter().filter_map(superset_database_entry));
            let fetched = (page + 1) * page_size;
            if limit.is_some() || items.len() < page_size || fetched >= count {
                break;
            }
        }
        Ok(databases)
    }

    async fn refresh_nodes(&self) -> Result<Vec<DatabaseNode>, String> {
        let nodes = match self.fixed_database_id {
            Some(database_id) => self
                .schemas(database_id)
                .await?
                .into_iter()
                .map(|schema| DatabaseNode { name: schema.clone(), database_id, schema: Some(schema) })
                .collect(),
            None => {
                let databases = self.list_superset_databases(None).await?;
                let schema_lists = futures::future::join_all(
                    databases.iter().map(|(database_id, _)| self.schemas(*database_id)),
                )
                .await;
                let mut nodes = Vec::new();
                let mut first_error = None;
                for ((database_id, name), schemas) in databases.iter().zip(schema_lists) {
                    match schemas {
                        Ok(schemas) => nodes.extend(schemas.into_iter().map(|schema| DatabaseNode {
                            name: format!("{name}/{schema}"),
                            database_id: *database_id,
                            schema: Some(schema),
                        })),
                        Err(error) => {
                            first_error.get_or_insert(error);
                        }
                    }
                }
                if nodes.is_empty() {
                    if let Some(error) = first_error {
                        return Err(error);
                    }
                }
                bi_gateway::dedupe_node_names(&mut nodes);
                nodes
            }
        };
        *self.nodes.lock().await = Some(nodes.clone());
        Ok(nodes)
    }

    /// Superset database id and SQL Lab schema for a DBX database name.
    async fn resolve(&self, database: Option<&str>) -> Result<(u64, Option<String>), String> {
        let name = database.map(str::trim).filter(|name| !name.is_empty());
        if let Some(database_id) = self.fixed_database_id {
            return Ok((database_id, name.map(str::to_string)));
        }
        let name = name.ok_or_else(|| "Select a Superset database first".to_string())?;
        let cached = self.nodes.lock().await.clone();
        let nodes = match cached {
            Some(nodes) if bi_gateway::find_node(&nodes, name).is_some() => nodes,
            _ => self.refresh_nodes().await?,
        };
        bi_gateway::find_node(&nodes, name)
            .map(|node| (node.database_id, node.schema.clone()))
            .ok_or_else(|| format!("Superset database '{name}' was not found"))
    }

    async fn run_sql(
        &self,
        database_id: u64,
        schema: Option<&str>,
        sql: &str,
        max_rows: Option<usize>,
    ) -> Result<QueryResult, String> {
        let started = Instant::now();
        let limit = max_rows.unwrap_or(crate::execution::MAX_ROWS).max(1);
        let body = json!({
            "database_id": database_id,
            "schema": schema.filter(|schema| !schema.is_empty()),
            "sql": sql,
            "runAsync": false,
            "json": true,
            "queryLimit": limit,
            "client_id": &uuid::Uuid::new_v4().simple().to_string()[..10],
            "sql_editor_id": "dbx",
            "tab": "DBX",
            "tmp_table_name": "",
            "select_as_cta": false,
            "ctas_method": "TABLE",
            "expand_data": true,
        });
        let value = self.api(Method::POST, EXECUTE_PATH, Some(&body)).await?;
        parse_execute_result(&value, limit, started.elapsed().as_millis())
    }

    /// One API call with the session, signing in on demand and re-authenticating
    /// once (refresh token, then a fresh login) when Superset answers 401.
    async fn api(&self, method: Method, path: &str, body: Option<&Value>) -> Result<Value, String> {
        let session = self.ensure_session().await?;
        match self.send(method.clone(), path, body, &session).await {
            Ok(value) => Ok(value),
            Err(ApiFailure::Unauthorized(_)) => {
                let session = self.reauthenticate(&session).await?;
                self.send(method, path, body, &session).await.map_err(ApiFailure::into_message)
            }
            Err(failure) => Err(failure.into_message()),
        }
    }

    async fn ensure_session(&self) -> Result<SupersetSession, String> {
        let mut guard = self.session.lock().await;
        if let Some(session) = guard.as_ref() {
            return Ok(session.clone());
        }
        let session = self.login().await?;
        *guard = Some(session.clone());
        Ok(session)
    }

    async fn reauthenticate(&self, stale: &SupersetSession) -> Result<SupersetSession, String> {
        let mut guard = self.session.lock().await;
        if let Some(current) = guard.as_ref().filter(|current| current.access_token != stale.access_token) {
            return Ok(current.clone());
        }
        let refreshed = match &stale.refresh_token {
            Some(refresh_token) => self.refresh(refresh_token).await.ok(),
            None => None,
        };
        let session = match refreshed {
            Some(session) => session,
            None => self.login().await?,
        };
        *guard = Some(session.clone());
        Ok(session)
    }

    async fn login(&self) -> Result<SupersetSession, String> {
        let body = json!({
            "username": self.username,
            "password": self.password,
            "provider": "db",
            "refresh": true,
        });
        let response = self
            .http
            .post(format!("{}{LOGIN_PATH}", self.site_url))
            .json(&body)
            .send()
            .await
            .map_err(|error| format!("Superset login request failed: {error}"))?;
        let (status, value) = read_json(response).await.map_err(ApiFailure::into_message)?;
        if !status.is_success() {
            return Err(format!("Superset login failed: {}", error_message(&value, status)));
        }
        let access_token = value.get("access_token").and_then(Value::as_str).unwrap_or_default().to_string();
        if access_token.is_empty() {
            return Err("Superset login response did not include an access token".into());
        }
        let refresh_token = value.get("refresh_token").and_then(Value::as_str).map(str::to_string);
        let csrf_token = self.csrf_token(&access_token).await?;
        Ok(SupersetSession { access_token, refresh_token, csrf_token })
    }

    async fn refresh(&self, refresh_token: &str) -> Result<SupersetSession, String> {
        let response = self
            .http
            .post(format!("{}{REFRESH_PATH}", self.site_url))
            .bearer_auth(refresh_token)
            .send()
            .await
            .map_err(|error| format!("Superset token refresh failed: {error}"))?;
        let (status, value) = read_json(response).await.map_err(ApiFailure::into_message)?;
        let access_token = value.get("access_token").and_then(Value::as_str).unwrap_or_default().to_string();
        if !status.is_success() || access_token.is_empty() {
            return Err(format!("Superset token refresh failed: {}", error_message(&value, status)));
        }
        let csrf_token = self.csrf_token(&access_token).await?;
        Ok(SupersetSession { access_token, refresh_token: Some(refresh_token.to_string()), csrf_token })
    }

    async fn csrf_token(&self, access_token: &str) -> Result<String, String> {
        let response = self
            .http
            .get(format!("{}{CSRF_PATH}", self.site_url))
            .bearer_auth(access_token)
            .send()
            .await
            .map_err(|error| format!("Superset CSRF token request failed: {error}"))?;
        let (status, value) = read_json(response).await.map_err(ApiFailure::into_message)?;
        if !status.is_success() {
            return Err(format!("Superset CSRF token request failed: {}", error_message(&value, status)));
        }
        Ok(value.get("result").and_then(Value::as_str).unwrap_or_default().to_string())
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
        session: &SupersetSession,
    ) -> Result<Value, ApiFailure> {
        let mut request = self
            .http
            .request(method, format!("{}{path}", self.site_url))
            .bearer_auth(&session.access_token)
            .header(reqwest::header::REFERER, &self.site_url);
        if !session.csrf_token.is_empty() {
            request = request.header("X-CSRFToken", &session.csrf_token);
        }
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request.send().await.map_err(|error| ApiFailure::Other(format!("Superset request failed: {error}")))?;
        let (status, value) = read_json(response).await?;
        if status == StatusCode::UNAUTHORIZED {
            return Err(ApiFailure::Unauthorized(format!("Superset: {}", error_message(&value, status))));
        }
        if !status.is_success() {
            return Err(ApiFailure::Other(format!("Superset: {}", error_message(&value, status))));
        }
        Ok(value)
    }
}

fn scope(schema: &Option<String>) -> SchemaScope<'_> {
    schema.as_deref().filter(|schema| !schema.is_empty()).map_or(SchemaScope::Current, SchemaScope::Named)
}

fn superset_database_entry(item: &Value) -> Option<(u64, String)> {
    let backend = item.get("backend").and_then(Value::as_str).unwrap_or_default();
    if !SUPPORTED_BACKENDS.contains(&backend) {
        return None;
    }
    Some((item.get("id").and_then(Value::as_u64)?, item.get("database_name").and_then(Value::as_str)?.to_string()))
}

async fn read_json(response: reqwest::Response) -> Result<(StatusCode, Value), ApiFailure> {
    let status = response.status();
    let text =
        response.text().await.map_err(|error| ApiFailure::Other(format!("Superset response read failed: {error}")))?;
    let value = serde_json::from_str(&text).unwrap_or_else(|_| Value::String(excerpt(&text)));
    Ok((status, value))
}

/// Superset reports errors as `{"errors":[{"message":…}]}`, `{"message":…}`
/// or `{"msg":…}` depending on the endpoint.
fn error_message(value: &Value, status: StatusCode) -> String {
    let from_errors = value
        .get("errors")
        .and_then(Value::as_array)
        .map(|errors| {
            errors
                .iter()
                .filter_map(|error| error.get("message").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("; ")
        })
        .filter(|message| !message.is_empty());
    let message = from_errors
        .or_else(|| value.get("message").map(|message| cell_string(message).unwrap_or_default()))
        .or_else(|| value.get("msg").and_then(Value::as_str).map(str::to_string))
        .or_else(|| value.as_str().map(str::to_string))
        .filter(|message| !message.is_empty());
    match message {
        Some(message) => format!("{message} (HTTP {status})"),
        None => format!("HTTP {status}"),
    }
}

fn parse_execute_result(value: &Value, limit: usize, elapsed_ms: u128) -> Result<QueryResult, String> {
    let status = value.get("status").and_then(Value::as_str).unwrap_or("success");
    if !status.eq_ignore_ascii_case("success") {
        if matches!(status, "pending" | "running" | "scheduled") {
            return Err(
                "Superset ran this query asynchronously; databases configured for async SQL Lab are not supported"
                    .into(),
            );
        }
        return Err(format!("Superset: query {status}: {}", error_message(value, StatusCode::OK)));
    }
    let column_specs = value.get("columns").and_then(Value::as_array).cloned().unwrap_or_default();
    let columns: Vec<String> = column_specs
        .iter()
        .map(|col| {
            col.get("name")
                .or_else(|| col.get("column_name"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        })
        .collect();
    let column_types: Vec<String> = column_specs
        .iter()
        .map(|col| col.get("type").and_then(Value::as_str).unwrap_or_default().to_string())
        .collect();
    let rows: Vec<Vec<Value>> = value
        .get("data")
        .and_then(Value::as_array)
        .map(|records| {
            records
                .iter()
                .map(|record| {
                    columns
                        .iter()
                        .map(|name| json_value_for_js(record.get(name).cloned().unwrap_or(Value::Null)))
                        .collect()
                })
                .collect()
        })
        .unwrap_or_default();
    let limiting_factor =
        value.get("query").and_then(|query| query.get("limitingFactor")).and_then(Value::as_str).unwrap_or_default();
    let truncated = LIMITED_FACTORS.contains(&limiting_factor) || rows.len() >= limit;
    Ok(bi_gateway::query_result(columns, column_types, rows, elapsed_ms, truncated))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn execute_result_orders_cells_by_columns() {
        let value = json!({
            "status": "success",
            "columns": [{ "name": "b", "type": "VARCHAR" }, { "column_name": "a", "type": "BIGINT" }],
            "data": [{ "a": 1, "b": "x" }, { "a": 2 }],
            "query": { "limitingFactor": "NOT_LIMITED" },
        });
        let result = parse_execute_result(&value, 100, 5).unwrap();
        assert_eq!(result.columns, vec!["b", "a"]);
        assert_eq!(result.column_types, vec!["VARCHAR", "BIGINT"]);
        assert_eq!(result.rows, vec![vec![json!("x"), json!(1)], vec![Value::Null, json!(2)]]);
        assert!(!result.truncated);
    }

    #[test]
    fn execute_result_reports_limit_and_async() {
        let limited = json!({ "status": "success", "columns": [], "data": [], "query": { "limitingFactor": "DROPDOWN" } });
        assert!(parse_execute_result(&limited, 100, 0).unwrap().truncated);
        let full_page = json!({ "status": "success", "columns": [{ "name": "a" }], "data": [{ "a": 1 }] });
        assert!(parse_execute_result(&full_page, 1, 0).unwrap().truncated);
        let running = json!({ "status": "running" });
        assert!(parse_execute_result(&running, 100, 0).unwrap_err().contains("asynchronously"));
    }

    #[test]
    fn error_message_reads_superset_shapes() {
        let errors = json!({ "errors": [{ "message": "Table doesn't exist" }] });
        assert_eq!(error_message(&errors, StatusCode::BAD_REQUEST), "Table doesn't exist (HTTP 400 Bad Request)");
        assert_eq!(error_message(&json!({ "message": "Not authorized" }), StatusCode::UNAUTHORIZED), "Not authorized (HTTP 401 Unauthorized)");
        assert_eq!(error_message(&json!({ "msg": "Token has expired" }), StatusCode::UNAUTHORIZED), "Token has expired (HTTP 401 Unauthorized)");
        assert_eq!(error_message(&json!({}), StatusCode::BAD_GATEWAY), "HTTP 502 Bad Gateway");
    }

    #[test]
    fn site_url_defaults_to_https() {
        assert_eq!(normalize_site_url("superset.example.dev/").unwrap(), "https://superset.example.dev");
        assert_eq!(normalize_site_url("http://10.0.0.2:8088").unwrap(), "http://10.0.0.2:8088");
        assert!(normalize_site_url("").is_err());
    }

    #[test]
    fn database_entries_keep_mysql_backends() {
        assert_eq!(
            superset_database_entry(&json!({ "id": 23, "database_name": "fi", "backend": "mysql" })),
            Some((23, "fi".to_string()))
        );
        assert_eq!(superset_database_entry(&json!({ "id": 5, "database_name": "pg", "backend": "postgresql" })), None);
        assert_eq!(superset_database_entry(&json!({ "id": 6, "backend": "mysql" })), None);
    }
}
