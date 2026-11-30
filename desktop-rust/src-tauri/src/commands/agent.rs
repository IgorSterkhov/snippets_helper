//! Trusted dedicated-window settings commands. Never exposed over MCP.
use crate::agent::{
    runtime::{IssuedCredential, Runtime, SettingsInput, SettingsStatus},
    AgentError,
};
use tauri::{State, WebviewWindow};

const SETTINGS_DOCUMENT: &str = "mcp-settings.html";

/// The privileged shell shares no replaceable UI assets with the main window.
pub(crate) fn requires_bundled_asset(path: &str) -> bool {
    path == SETTINGS_DOCUMENT || path.starts_with("mcp-settings/")
}

fn require_mcp_settings(window: &WebviewWindow) -> Result<(), AgentError> {
    if window
        .url()
        .is_ok_and(|url| trusted_settings_window(window.label(), &url))
    {
        return Ok(());
    }
    Err(AgentError::new(
        "forbidden",
        "MCP settings require the dedicated local settings window",
    ))
}

fn trusted_settings_window(label: &str, url: &tauri::Url) -> bool {
    // The existing main window can host remote frames. Its top-level URL is
    // not evidence of the invoking frame, so never authorize that window.
    #[cfg(windows)]
    let origin = ("http", Some("khapp.localhost"));
    #[cfg(not(windows))]
    let origin = ("khapp", Some("localhost"));
    label == "mcp_settings"
        && (url.scheme(), url.host_str()) == origin
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url.path().strip_prefix('/') == Some(SETTINGS_DOCUMENT)
}

#[tauri::command]
pub async fn agent_get_settings(
    window: WebviewWindow,
    state: State<'_, Runtime>,
) -> Result<SettingsStatus, AgentError> {
    require_mcp_settings(&window)?;
    state.status().await
}

#[tauri::command]
pub async fn agent_set_settings(
    window: WebviewWindow,
    state: State<'_, Runtime>,
    settings: SettingsInput,
) -> Result<SettingsStatus, AgentError> {
    require_mcp_settings(&window)?;
    state.configure(settings).await
}

#[tauri::command]
pub async fn agent_rotate_credential(
    window: WebviewWindow,
    state: State<'_, Runtime>,
) -> Result<IssuedCredential, AgentError> {
    require_mcp_settings(&window)?;
    state.rotate().await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mcp_runtime_settings_origin_is_only_the_dedicated_local_webview() {
        #[cfg(windows)]
        let origin = "http://khapp.localhost";
        #[cfg(not(windows))]
        let origin = "khapp://localhost";
        for url in [
            format!("{origin}/mcp-settings.html"),
            format!("{origin}/mcp-settings.html#settings"),
        ] {
            let url = tauri::Url::parse(&url).unwrap();
            assert!(trusted_settings_window("mcp_settings", &url), "{url}");
            assert!(!trusted_settings_window("main", &url));
        }
        for url in [
            "https://ister-app.ru/mcp-settings.html",
            "https://khapp.localhost.example/mcp-settings.html",
            "https://khapp.localhost/mcp-settings.html",
            "http://khapp.localhost:9999/mcp-settings.html",
            "khapp://localhost/index.html",
        ] {
            assert!(
                !trusted_settings_window("mcp_settings", &tauri::Url::parse(url).unwrap()),
                "{url}"
            );
        }
        assert!(requires_bundled_asset("mcp-settings.html"));
        assert!(requires_bundled_asset("mcp-settings/index.js"));
        assert!(!requires_bundled_asset("index.html"));
    }
}
