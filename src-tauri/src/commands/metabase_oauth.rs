use std::sync::Arc;
use tauri::State;

use dbx_core::connection::AppState;
use dbx_core::metabase_oauth::authorize_with_browser;

/// Browser sign-in to Metabase's MCP endpoint. Returns the token set as the
/// JSON string the connection stores in its `password` field.
#[tauri::command]
pub async fn metabase_oauth_browser_authorize(
    state: State<'_, Arc<AppState>>,
    site_url: String,
) -> Result<String, String> {
    let opener = state
        .salesforce_browser_opener()
        .ok_or_else(|| "Metabase sign-in is only available in the desktop app.".to_string())?;
    authorize_with_browser(&site_url, &opener).await.map(|tokens| tokens.to_password())
}
