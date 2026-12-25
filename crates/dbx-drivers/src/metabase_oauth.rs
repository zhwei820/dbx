//! OAuth for Metabase's MCP endpoint (`/api/metabase-mcp`).
//!
//! Same contract `claude mcp login` relies on: RFC 8414 discovery, RFC 7591
//! dynamic client registration of a public client, Authorization Code + PKCE
//! (S256) through the system browser, and RFC 8707 `resource` on every token
//! request. A fresh client is registered on each browser login because the
//! loopback redirect port is chosen per login; refresh only needs the client id.
//!
//! The resulting [`MetabaseTokenSet`] is stored as JSON in the connection's
//! `password` field, so it rides the existing per-connection secret storage.
//! A refresh token rotated by the server is kept in memory only: after an app
//! restart an invalidated refresh token surfaces as "sign in again".

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

use crate::salesforce_oauth::SfBrowserOpener;

pub const METABASE_MCP_PATH: &str = "/api/metabase-mcp";
const BROWSER_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const HTTP_TIMEOUT: Duration = Duration::from_secs(20);
const CALLBACK_PATH: &str = "/callback";
const MAX_CALLBACK_REQUEST_BYTES: usize = 16 * 1024;
/// `execute_sql` needs `agent:sql:execute`. `mb:full` lets the same token call
/// REST `/api/database`, the only complete database listing (the MCP one stops
/// at 25 items).
const OAUTH_SCOPES: &str = "mb:full agent:sql:execute agent:resource:read agent:search";
/// Refresh this long before the advertised expiry so an in-flight request does
/// not race the deadline.
const EXPIRY_SKEW_SECS: u64 = 60;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct MetabaseTokenSet {
    pub client_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    pub access_token: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    /// Unix seconds; `None` when the server did not send `expires_in`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
}

impl MetabaseTokenSet {
    pub fn from_password(password: &str) -> Result<Self, String> {
        let password = password.trim();
        if password.is_empty() {
            return Err("Metabase is not signed in. Open the connection and click \"Sign in with Metabase\".".into());
        }
        let tokens: Self = serde_json::from_str(password)
            .map_err(|_| "Metabase sign-in data is invalid. Sign in with Metabase again.".to_string())?;
        if tokens.access_token.is_empty() && tokens.refresh_token.is_none() {
            return Err("Metabase sign-in data is empty. Sign in with Metabase again.".into());
        }
        Ok(tokens)
    }

    pub fn to_password(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    pub fn is_expired(&self) -> bool {
        self.expires_at.is_some_and(|expires_at| unix_now() + EXPIRY_SKEW_SECS >= expires_at)
    }
}

#[derive(Debug, Clone, Deserialize)]
struct AuthorizationServerMetadata {
    authorization_endpoint: String,
    token_endpoint: String,
    #[serde(default)]
    registration_endpoint: Option<String>,
}

/// Normalizes what the user typed (site URL or the full MCP URL) to the site
/// base URL without a trailing slash.
pub fn normalize_site_url(raw: &str) -> Result<String, String> {
    let raw = raw.trim().trim_end_matches('/');
    if raw.is_empty() {
        return Err("Metabase URL is required".into());
    }
    let with_scheme =
        if raw.starts_with("http://") || raw.starts_with("https://") { raw.to_string() } else { format!("https://{raw}") };
    let base = with_scheme.strip_suffix(METABASE_MCP_PATH).unwrap_or(&with_scheme).trim_end_matches('/').to_string();
    let parsed = Url::parse(&base).map_err(|error| format!("Metabase URL is invalid: {error}"))?;
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err("Metabase URL is missing a host".into());
    }
    Ok(base)
}

pub fn mcp_url(site_url: &str) -> String {
    format!("{site_url}{METABASE_MCP_PATH}")
}

fn http_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(HTTP_TIMEOUT)
        .build()
        .map_err(|error| oauth_error(format!("failed to create HTTP client: {error}")))
}

async fn discover(client: &reqwest::Client, site_url: &str) -> Result<AuthorizationServerMetadata, String> {
    let url = format!("{site_url}/.well-known/oauth-authorization-server");
    let response =
        client.get(&url).send().await.map_err(|error| oauth_error(format!("cannot reach {url}: {error}")))?;
    let status = response.status();
    if !status.is_success() {
        return Err(oauth_error(format!(
            "{url} returned HTTP {status}; this Metabase version may not offer  OAuth"
        )));
    }
    response.json().await.map_err(|error| oauth_error(format!("invalid authorization server metadata: {error}")))
}

async fn register_client(
    client: &reqwest::Client,
    registration_endpoint: &str,
    redirect_uri: &str,
) -> Result<(String, Option<String>), String> {
    let body = serde_json::json!({
        "client_name": "DBX",
        "redirect_uris": [redirect_uri],
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": "none",
        "scope": OAUTH_SCOPES,
    });
    let response = client
        .post(registration_endpoint)
        .json(&body)
        .send()
        .await
        .map_err(|error| oauth_error(format!("client registration failed: {error}")))?;
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(oauth_error(format!("client registration returned HTTP {status}: {}", excerpt(&text))));
    }
    let value: Value = serde_json::from_str(&text)
        .map_err(|error| oauth_error(format!("invalid client registration response: {error}")))?;
    let client_id = value.get("client_id").and_then(Value::as_str).unwrap_or_default().to_string();
    if client_id.is_empty() {
        return Err(oauth_error("client registration response did not include a client_id"));
    }
    let client_secret =
        value.get("client_secret").and_then(Value::as_str).filter(|secret| !secret.is_empty()).map(str::to_string);
    Ok((client_id, client_secret))
}

/// Browser login. Blocks until the user finishes, denies, or 5 minutes pass.
pub async fn authorize_with_browser(site_url: &str, opener: &SfBrowserOpener) -> Result<MetabaseTokenSet, String> {
    let site_url = normalize_site_url(site_url)?;
    let deadline = Instant::now() + BROWSER_TIMEOUT;
    let client = http_client()?;
    let metadata = discover(&client, &site_url).await?;
    let registration_endpoint = metadata
        .registration_endpoint
        .as_deref()
        .ok_or_else(|| oauth_error("this Metabase does not allow dynamic client registration"))?;

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|error| oauth_error(format!("cannot open a local callback port: {error}")))?;
    let port = listener.local_addr().map_err(|error| oauth_error(error.to_string()))?.port();
    let redirect_uri = format!("http://127.0.0.1:{port}{CALLBACK_PATH}");
    let (client_id, client_secret) = register_client(&client, registration_endpoint, &redirect_uri).await?;

    let resource = mcp_url(&site_url);
    let state = random_url_safe_value();
    let verifier = random_url_safe_value();
    let mut authorize_url = Url::parse(&metadata.authorization_endpoint)
        .map_err(|error| oauth_error(format!("invalid authorization endpoint: {error}")))?;
    authorize_url
        .query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", &client_id)
        .append_pair("redirect_uri", &redirect_uri)
        .append_pair("scope", OAUTH_SCOPES)
        .append_pair("state", &state)
        .append_pair("code_challenge", &s256_challenge(&verifier))
        .append_pair("code_challenge_method", "S256")
        .append_pair("resource", &resource);
    opener(authorize_url.as_str())?;

    let remaining = deadline.saturating_duration_since(Instant::now());
    let code = tokio::time::timeout(remaining, wait_for_callback(listener, &state))
        .await
        .map_err(|_| oauth_error("browser authorization timed out"))??;

    let mut form = vec![
        ("grant_type", "authorization_code".to_string()),
        ("client_id", client_id.clone()),
        ("code", code),
        ("redirect_uri", redirect_uri),
        ("code_verifier", verifier),
        ("resource", resource),
    ];
    if let Some(secret) = &client_secret {
        form.push(("client_secret", secret.clone()));
    }
    let value = post_token_form(&client, &metadata.token_endpoint, &form).await?;
    token_set_from_value(&value, client_id, client_secret, None)
}

/// Exchanges the refresh token. Keeps the old refresh token when the server
/// does not rotate it.
pub async fn refresh(site_url: &str, tokens: &MetabaseTokenSet) -> Result<MetabaseTokenSet, String> {
    let refresh_token = tokens
        .refresh_token
        .clone()
        .ok_or_else(|| oauth_error("the Metabase session expired and no refresh token is stored; sign in again"))?;
    let site_url = normalize_site_url(site_url)?;
    let client = http_client()?;
    let metadata = discover(&client, &site_url).await?;
    let mut form = vec![
        ("grant_type", "refresh_token".to_string()),
        ("client_id", tokens.client_id.clone()),
        ("refresh_token", refresh_token.clone()),
        ("resource", mcp_url(&site_url)),
    ];
    if let Some(secret) = &tokens.client_secret {
        form.push(("client_secret", secret.clone()));
    }
    let value = post_token_form(&client, &metadata.token_endpoint, &form)
        .await
        .map_err(|error| format!("{error}. Sign in with Metabase again."))?;
    token_set_from_value(&value, tokens.client_id.clone(), tokens.client_secret.clone(), Some(refresh_token))
}

async fn post_token_form(
    client: &reqwest::Client,
    token_endpoint: &str,
    form: &[(&str, String)],
) -> Result<Value, String> {
    let response = client
        .post(token_endpoint)
        .form(form)
        .send()
        .await
        .map_err(|error| oauth_error(format!("token request failed: {error}")))?;
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    let value: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    if status.is_success() {
        return Ok(value);
    }
    let error = value.get("error").and_then(Value::as_str).unwrap_or_default();
    if error.is_empty() {
        return Err(oauth_error(format!("token endpoint returned HTTP {status}: {}", excerpt(&text))));
    }
    let description =
        value.get("error_description").and_then(Value::as_str).map(|text| format!(": {text}")).unwrap_or_default();
    Err(oauth_error(format!("{error}{description}")))
}

fn token_set_from_value(
    value: &Value,
    client_id: String,
    client_secret: Option<String>,
    previous_refresh_token: Option<String>,
) -> Result<MetabaseTokenSet, String> {
    let access_token = value.get("access_token").and_then(Value::as_str).unwrap_or_default().to_string();
    if access_token.is_empty() {
        return Err(oauth_error("token response did not include an access token"));
    }
    let refresh_token = value
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
        .map(str::to_string)
        .or(previous_refresh_token);
    let expires_at = value.get("expires_in").and_then(Value::as_u64).map(|seconds| unix_now() + seconds);
    Ok(MetabaseTokenSet { client_id, client_secret, access_token, refresh_token, expires_at })
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|elapsed| elapsed.as_secs()).unwrap_or_default()
}

fn oauth_error(message: impl AsRef<str>) -> String {
    format!("Metabase OAuth: {}", message.as_ref())
}

fn excerpt(text: &str) -> String {
    text.chars().take(300).collect()
}

fn random_url_safe_value() -> String {
    let mut bytes = [0_u8; 32];
    bytes[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    bytes[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    URL_SAFE_NO_PAD.encode(bytes)
}

fn s256_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// Returns the authorization code. Requests with the wrong path or state are
/// answered and ignored so a stray browser hit cannot end the flow.
async fn wait_for_callback(listener: TcpListener, expected_state: &str) -> Result<String, String> {
    loop {
        let (mut stream, _) =
            listener.accept().await.map_err(|error| oauth_error(format!("callback listener failed: {error}")))?;
        let mut buffer = Vec::with_capacity(1024);
        let mut chunk = [0_u8; 1024];
        while buffer.len() < MAX_CALLBACK_REQUEST_BYTES && !buffer.windows(4).any(|window| window == b"\r\n\r\n") {
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(read) => buffer.extend_from_slice(&chunk[..read]),
            }
        }
        let request = String::from_utf8_lossy(&buffer);
        let target = request.lines().next().and_then(|line| line.split_whitespace().nth(1)).unwrap_or_default();
        match parse_callback(target, expected_state) {
            CallbackOutcome::Code(code) => {
                write_callback_response(&mut stream, true).await;
                return Ok(code);
            }
            CallbackOutcome::Denied(message) => {
                write_callback_response(&mut stream, false).await;
                return Err(oauth_error(message));
            }
            CallbackOutcome::Ignore => write_callback_response(&mut stream, false).await,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum CallbackOutcome {
    Code(String),
    Denied(String),
    Ignore,
}

fn parse_callback(target: &str, expected_state: &str) -> CallbackOutcome {
    let Ok(url) = Url::parse(&format!("http://127.0.0.1{target}")) else { return CallbackOutcome::Ignore };
    if url.path() != CALLBACK_PATH {
        return CallbackOutcome::Ignore;
    }
    let query = |name: &str| url.query_pairs().find(|(key, _)| key == name).map(|(_, value)| value.into_owned());
    if query("state").as_deref() != Some(expected_state) {
        return CallbackOutcome::Ignore;
    }
    if let Some(error) = query("error") {
        let detail = query("error_description").map(|text| format!(": {text}")).unwrap_or_default();
        return CallbackOutcome::Denied(format!("Metabase returned {error}{detail}"));
    }
    match query("code") {
        Some(code) if !code.is_empty() => CallbackOutcome::Code(code),
        _ => CallbackOutcome::Ignore,
    }
}

async fn write_callback_response(stream: &mut tokio::net::TcpStream, success: bool) {
    let (status, title) = if success {
        ("200 OK", "Metabase authorization received. Return to DBX.")
    } else {
        ("400 Bad Request", "DBX could not complete the Metabase authorization. Return to DBX for details.")
    };
    let html = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>DBX</title></head><body style=\"font-family:system-ui;margin:48px\"><h1 style=\"font-size:20px\">{title}</h1></body></html>"
    );
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Security-Policy: default-src 'none'; style-src 'unsafe-inline'\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
        html.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_site_url_accepts_site_or_mcp_url() {
        assert_eq!(normalize_site_url("metabase.example.com/").unwrap(), "https://metabase.example.com");
        assert_eq!(
            normalize_site_url("https://metabase.example.com/api/metabase-mcp").unwrap(),
            "https://metabase.example.com"
        );
        assert_eq!(normalize_site_url("http://10.0.0.1:3000").unwrap(), "http://10.0.0.1:3000");
        assert!(normalize_site_url("  ").is_err());
    }

    #[test]
    fn callback_requires_matching_state_and_path() {
        assert_eq!(parse_callback("/callback?code=abc&state=s1", "s1"), CallbackOutcome::Code("abc".into()));
        assert_eq!(parse_callback("/callback?code=abc&state=other", "s1"), CallbackOutcome::Ignore);
        assert_eq!(parse_callback("/favicon.ico", "s1"), CallbackOutcome::Ignore);
        assert!(matches!(
            parse_callback("/callback?error=access_denied&state=s1", "s1"),
            CallbackOutcome::Denied(message) if message.contains("access_denied")
        ));
    }

    #[test]
    fn token_set_keeps_previous_refresh_token_when_not_rotated() {
        let value = serde_json::json!({ "access_token": "new", "expires_in": 3600 });
        let tokens = token_set_from_value(&value, "cid".into(), None, Some("old-refresh".into())).unwrap();
        assert_eq!(tokens.refresh_token.as_deref(), Some("old-refresh"));
        assert!(!tokens.is_expired());
        assert!(token_set_from_value(&serde_json::json!({}), "cid".into(), None, None).is_err());
    }

    #[test]
    fn token_set_round_trips_through_password_field() {
        let tokens = MetabaseTokenSet {
            client_id: "cid".into(),
            client_secret: None,
            access_token: "at".into(),
            refresh_token: Some("rt".into()),
            expires_at: Some(1),
        };
        let restored = MetabaseTokenSet::from_password(&tokens.to_password()).unwrap();
        assert_eq!(restored, tokens);
        assert!(restored.is_expired());
        assert!(MetabaseTokenSet::from_password("").is_err());
        assert!(MetabaseTokenSet::from_password("not json").is_err());
    }
}
