//! Trusted dedicated-window commands. Never exposed over MCP.
use crate::agent::{
    journal,
    runtime::{Runtime, SelectableFolder, SettingsInput, SettingsStatus},
    AgentError, RecordRef,
};
use crate::db::DbState;
use serde::Serialize;
use std::path::{Path, PathBuf};
use tauri::http::{Method, Response, StatusCode};
use tauri::{AppHandle, Manager, State, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

pub(crate) const LABEL: &str = "mcp_settings";
const URI: &str = "khmcp://localhost/mcp-settings.html";
pub(crate) const POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self'; connect-src ipc: http://ipc.localhost https://ipc.localhost; child-src 'none'; worker-src 'none'; frame-src 'none'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'; object-src 'none'";

pub(crate) fn asset(path: &str) -> Option<(&'static str, &'static [u8])> {
    match path {
        "/mcp-settings.html" => Some((
            "text/html; charset=utf-8",
            include_bytes!("../../../src/mcp-settings.html"),
        )),
        "/mcp-settings/view.js" => Some((
            "text/javascript; charset=utf-8",
            include_bytes!("../../../src/mcp-settings/view.js"),
        )),
        "/mcp-settings/history.js" => Some((
            "text/javascript; charset=utf-8",
            include_bytes!("../../../src/mcp-settings/history.js"),
        )),
        "/mcp-settings/view.css" => Some((
            "text/css; charset=utf-8",
            include_bytes!("../../../src/mcp-settings/view.css"),
        )),
        _ => None,
    }
}

pub(crate) fn embed_response(asset: Option<(&str, &[u8])>) -> Response<Vec<u8>> {
    if let Some((mime, bytes)) = asset {
        return Response::builder()
            .status(StatusCode::OK)
            .header("Content-Type", mime)
            .header("Content-Security-Policy", POLICY)
            .header("Cache-Control", "no-store")
            .header("X-Content-Type-Options", "nosniff")
            .header("X-Frame-Options", "DENY")
            .header("Referrer-Policy", "no-referrer")
            .body(bytes.to_vec())
            .unwrap();
    }
    Response::builder().status(StatusCode::NOT_FOUND).body(Vec::new()).unwrap()
}

pub(crate) fn register_settings_protocol(
    builder: tauri::Builder<tauri::Wry>,
) -> tauri::Builder<tauri::Wry> {
    builder.register_uri_scheme_protocol("khmcp", |ctx, req| {
        #[cfg(all(feature = "portable-qa", any(windows, test)))]
        if ctx.app_handle().try_state::<crate::agent::qa_profile::Session>().is_some()
            && !crate::portable_qa::fixed_scheme_origin(req.uri(), "khmcp")
        {
            return embed_response(None);
        }
        let response = if ctx.webview_label() == LABEL
            && req.method() == Method::GET
            && req.uri().query().is_none()
        {
            asset(req.uri().path())
        } else {
            None
        };
        embed_response(response)
    })
}

/// Refuse these pages on the replaceable OTA origin, even from the package.
pub(crate) fn reserved_asset(path: &str) -> bool {
    path == "mcp-settings.html" || path.starts_with("mcp-settings/")
}

fn trusted_document(url: &tauri::Url) -> bool {
    #[cfg(windows)]
    const DOCUMENT: &str = "http://khmcp.localhost/mcp-settings.html";
    #[cfg(not(windows))]
    const DOCUMENT: &str = URI;
    url.as_str() == DOCUMENT
}

fn require_mcp_settings(window: &WebviewWindow) -> Result<(), AgentError> {
    if window.label() == LABEL && window.url().is_ok_and(|url| trusted_document(&url)) {
        return Ok(());
    }
    Err(AgentError::new(
        "forbidden",
        "MCP settings require the dedicated local settings window",
    ))
}

#[tauri::command]
pub async fn open_mcp_settings(app: AppHandle, window: WebviewWindow) -> Result<(), String> {
    let qa_storage = qa_webview_data_directory(&app);
    let portable_qa = qa_storage.is_some();
    let document = if portable_qa { window.url().ok() } else { None };
    if !can_open_settings(window.label(), document.as_ref(), portable_qa) {
        return Err("Open MCP from the main Settings window".into());
    }
    let window_error = |error: tauri::Error| {
        if portable_qa { "Could not open the QA settings window".into() } else { error.to_string() }
    };
    let runtime = app.state::<Runtime>();
    let _opening = runtime.lock_review_window_open().await;
    if let Some(window) = app.get_webview_window(LABEL) {
        window.show().map_err(window_error)?;
        window.unminimize().map_err(window_error)?;
        return window.set_focus().map_err(window_error);
    }
    let url = URI.parse().map_err(|_| "Invalid MCP settings document")?;
    let epoch = runtime.begin_write_review();
    let mut builder = WebviewWindowBuilder::new(&app, LABEL, WebviewUrl::CustomProtocol(url))
        .title(if portable_qa { "Local MCP · Keyboard Helper QA" } else { "Local MCP · Keyboard Helper" })
        .inner_size(760.0, 600.0)
        .min_inner_size(430.0, 380.0)
        .incognito(true)
        .always_on_top(window.is_always_on_top().unwrap_or(false))
        .visible(false)
        .devtools(false)
        .on_navigation(|url| trusted_document(url) || url.as_str() == URI)
        .on_new_window(|_, _| tauri::webview::NewWindowResponse::Deny);
    if let Some(directory) = qa_storage {
        builder = builder.data_directory(directory).disable_drag_drop_handler();
    }
    let dedicated = match builder.build() {
        Ok(dedicated) => dedicated,
        Err(e) => {
            runtime.retire_write_review(epoch);
            return Err(window_error(e));
        }
    };
    let owner = app.clone();
    dedicated.on_window_event(move |event| {
        if matches!(event, tauri::WindowEvent::CloseRequested { .. } | tauri::WindowEvent::Destroyed) {
            if let Some(runtime) = owner.try_state::<Runtime>() {
                runtime.retire_write_review(epoch);
            }
        }
    });
    dedicated.show().map_err(window_error)?;
    dedicated.set_focus().map_err(window_error)
}

fn can_open_settings(label: &str, document: Option<&tauri::Url>, portable_qa: bool) -> bool {
    if !portable_qa {
        return label == "main";
    }
    #[cfg(all(feature = "portable-qa", any(windows, test)))]
    return document.is_some_and(|url| crate::portable_qa::is_dashboard(label, url));
    #[cfg(not(all(feature = "portable-qa", any(windows, test))))]
    {
        let _ = document;
        false
    }
}

fn qa_webview_data_directory(app: &AppHandle) -> Option<PathBuf> {
    #[cfg(all(feature = "portable-qa", any(windows, test)))]
    return app.try_state::<crate::agent::qa_profile::Session>()
        .map(|session| session.webview_dir().to_path_buf());
    #[cfg(not(all(feature = "portable-qa", any(windows, test))))]
    {
        let _ = app;
        None
    }
}

pub(crate) fn restrict<R: tauri::Runtime>(
    handler: impl Fn(tauri::ipc::Invoke<R>) -> bool + Send + Sync + 'static,
) -> impl Fn(tauri::ipc::Invoke<R>) -> bool + Send + Sync + 'static {
    move |invoke| {
        if invoke.message.webview_ref().label() == LABEL
            && !matches!(
                invoke.message.command(),
                "agent_get_settings"
                    | "agent_set_settings"
                    | "agent_rotate_credential"
                    | "agent_rotate_write_credential"
                    | "agent_revoke_credential"
                    | "agent_list_operations"
                    | "agent_get_operation"
                    | "agent_mark_seen"
                    | "agent_undo_operation"
                    | "agent_undo_record"
            )
        {
            invoke.resolver.reject("Unavailable in the MCP settings window");
            return true;
        }
        handler(invoke)
    }
}

#[derive(Serialize)]
pub(crate) struct ConnectionView {
    status: SettingsStatus,
    folders: Vec<SelectableFolder>,
    folders_truncated: bool,
    language: &'static str,
    platform: &'static str,
    setup: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    portable_qa: bool,
}

impl ConnectionView {
    fn into_wire(self) -> Result<String, AgentError> {
        // Tauri 2.10's postMessage fallback routes large object/array
        // responses via a shared channel-data queue. Use a scalar response
        // for the private folder catalog and never send a token on a channel.
        Ok(serde_json::to_string(&self)?)
    }
}

#[tauri::command]
pub async fn agent_get_settings(
    window: WebviewWindow,
    state: State<'_, Runtime>,
) -> Result<String, AgentError> {
    require_mcp_settings(&window)?;
    let computer = hostname::get().unwrap_or_default();
    let view = state.view(&computer.to_string_lossy()).await?;
    let portable_qa = qa_webview_data_directory(window.app_handle()).is_some();
    let setup = view
        .status
        .endpoint
        .as_deref()
        .and_then(|endpoint| setup_for(&std::env::current_exe().ok()?, endpoint, portable_qa));
    ConnectionView {
        status: view.status,
        folders: view.folders,
        folders_truncated: view.folders_truncated,
        language: view.language,
        platform: std::env::consts::OS,
        setup,
        portable_qa,
    }
    .into_wire()
}

#[tauri::command]
pub async fn agent_set_settings(
    window: WebviewWindow,
    state: State<'_, Runtime>,
    settings: SettingsInput,
) -> Result<(), AgentError> {
    require_mcp_settings(&window)?;
    if settings.enabled
        && !settings
            .modules
            .iter()
            .any(|m| m != "notes" || !settings.note_folder_uuids.is_empty())
    {
        return Err(AgentError::new("invalid", "Select at least one read scope"));
    }
    state.configure(settings).await.map(|_| ())
}

#[tauri::command]
pub async fn agent_rotate_credential(
    window: WebviewWindow,
    state: State<'_, Runtime>,
) -> Result<String, AgentError> {
    require_mcp_settings(&window)?;
    Ok(state.rotate().await?.token)
}

#[tauri::command]
pub async fn agent_revoke_credential(
    window: WebviewWindow,
    state: State<'_, Runtime>,
) -> Result<(), AgentError> {
    require_mcp_settings(&window)?;
    state.revoke().await.map(|_| ())
}

#[tauri::command]
pub async fn agent_rotate_write_credential(
    window: WebviewWindow,
    state: State<'_, Runtime>,
    review: String,
    settings: SettingsInput,
) -> Result<String, AgentError> {
    require_mcp_settings(&window)?;
    Ok(state.rotate_write(&review, settings).await?.token)
}

async fn journal_read<T: Send + 'static>(
    db: DbState,
    read: impl FnOnce(&rusqlite::Connection) -> Result<T, AgentError> + Send + 'static,
) -> Result<T, AgentError> {
    tokio::task::spawn_blocking(move || {
        let mut conn = db.lock_recover();
        let tx = conn.transaction()?;
        read(&tx)
    }).await.map_err(|_| AgentError::new("unavailable", "Journal worker is unavailable"))?
}

#[tauri::command]
pub async fn agent_list_operations(window: WebviewWindow, state: State<'_, DbState>, before: Option<i64>, limit: Option<usize>) -> Result<String, AgentError> {
    require_mcp_settings(&window)?;
    journal_read(state.inner().clone(), move |conn| journal::list(conn, before, limit)).await
}

#[tauri::command]
pub async fn agent_get_operation(window: WebviewWindow, state: State<'_, DbState>, operation_id: String) -> Result<String, AgentError> {
    require_mcp_settings(&window)?;
    journal_read(state.inner().clone(), move |conn| journal::detail(conn, &operation_id)).await
}

#[tauri::command]
pub async fn agent_mark_seen(window: WebviewWindow, state: State<'_, DbState>, through: i64) -> Result<i64, AgentError> {
    require_mcp_settings(&window)?;
    let db = state.inner().clone();
    tokio::task::spawn_blocking(move || journal::mark_seen(&mut db.lock_recover(), through))
        .await.map_err(|_| AgentError::new("unavailable", "Journal worker is unavailable"))?
}

#[tauri::command]
pub async fn agent_unread_count(window: WebviewWindow, state: State<'_, DbState>) -> Result<i64, AgentError> {
    if window.label() != "main" || !window.url().is_ok_and(|url| {
        #[cfg(windows)]
        let origin = ("http", Some("khapp.localhost"));
        #[cfg(not(windows))]
        let origin = ("khapp", Some("localhost"));
        (url.scheme(), url.host_str()) == origin && url.port().is_none()
            && url.username().is_empty() && url.password().is_none()
    }) {
        return Err(AgentError::new("forbidden", "Only the main local window can read the badge count"));
    }
    journal_read(state.inner().clone(), journal::unread_count).await
}

#[tauri::command]
pub async fn agent_undo_operation(window: WebviewWindow, state: State<'_, Runtime>, operation_id: String) -> Result<String, AgentError> {
    require_mcp_settings(&window)?;
    state.undo(operation_id, None).await
}

#[tauri::command]
pub async fn agent_undo_record(window: WebviewWindow, state: State<'_, Runtime>, operation_id: String, target: RecordRef) -> Result<String, AgentError> {
    require_mcp_settings(&window)?;
    state.undo(operation_id, Some(target)).await
}

#[cfg(windows)]
const BRIDGE: &str = "keyboard-helper-mcp.exe";
#[cfg(not(windows))]
const BRIDGE: &str = "keyboard-helper-mcp";

// Only the packaged sibling of the running app is eligible, never a PATH
// lookup or a renderer-supplied command. Keep the original spelling (normally
// ordinary Win32 rather than a verbatim path) after checking its identity.
pub(crate) fn verified_bridge(app: &Path) -> Option<PathBuf> {
    let parent = app.parent()?;
    if !app.is_absolute() {
        return None;
    }
    let candidate = parent.join(BRIDGE);
    let metadata = candidate.symlink_metadata().ok()?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o111 == 0 {
            return None;
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return None;
        }
    }
    let installed = app.canonicalize().ok()?;
    let bridge = candidate.canonicalize().ok()?;
    if bridge.parent()? != installed.parent()? || bridge.file_name()? != BRIDGE {
        return None;
    }
    Some(candidate)
}

fn setup_for(app: &Path, endpoint: &str, portable_qa: bool) -> Option<String> {
    let command = verified_bridge(app)?;
    let server = if portable_qa { "keyboard_helper_qa" } else { "keyboard_helper" };
    Some(format!(
        "[mcp_servers.{server}]\ncommand = {}\nargs = [\"--endpoint\", {}]\nenv_vars = [\"KEYBOARD_HELPER_MCP_TOKEN\"]\n",
        toml_string(command.to_str()?)?,
        toml_string(endpoint)?,
    ))
}

fn toml_string(value: &str) -> Option<String> {
    // JSON quoted strings use TOML-compatible escapes, except JSON does not
    // require escaping DEL, which TOML disallows literally.
    Some(serde_json::to_string(value).ok()?.replace('\u{7f}', "\\u007F"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "portable-qa")]
    #[test]
    fn qa_open_settings_requires_dashboard_label_and_exact_origin_and_document() {
        #[cfg(windows)]
        let document = "http://khqa.localhost/index.html";
        #[cfg(not(windows))]
        let document = "khqa://localhost/index.html";
        let url = document.parse().unwrap();
        assert!(can_open_settings("main", None, false));
        assert!(!can_open_settings("qa_dashboard", Some(&url), false));
        assert!(can_open_settings("qa_dashboard", Some(&url), true));
        assert!(!can_open_settings("main", Some(&url), true));
        assert!(!can_open_settings("qa_dashboard", None, true));
        for bad in [format!("{document}?x=1"), format!("{document}#x"),
                    document.replace("index.html", "other.html"),
                    "https://example.test/index.html".into()] {
            assert!(!can_open_settings("qa_dashboard", Some(&bad.parse().unwrap()), true), "{bad}");
        }
    }

    #[test]
    fn settings_document_excludes_ota_frames_fragments_and_queries() {
        #[cfg(windows)]
        let origin = "http://khmcp.localhost";
        #[cfg(not(windows))]
        let origin = "khmcp://localhost";
        assert!(trusted_document(
            &format!("{origin}/mcp-settings.html").parse().unwrap()
        ));
        for url in [
            format!("{origin}/mcp-settings.html#settings"),
            format!("{origin}/mcp-settings.html?arg=1"),
            "http://khapp.localhost/mcp-settings.html".into(),
            "khapp://localhost/mcp-settings.html".into(),
            "https://khmcp.localhost/mcp-settings.html".into(),
            "http://khmcp.localhost:9999/mcp-settings.html".into(),
            "http://evil@khmcp.localhost/mcp-settings.html".into(),
        ] {
            assert!(!trusted_document(&url.parse().unwrap()), "{url}");
        }
        assert!(reserved_asset("mcp-settings.html"));
        assert!(reserved_asset("mcp-settings/view.js"));
        assert!(!reserved_asset("index.html"));
        assert!(asset("/mcp-settings.html").is_some());
        assert!(asset("/index.html").is_none());
    }

    #[test]
    fn config_is_unavailable_until_absolute_packaged_sibling_exists() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("application");
        let bridge = dir.path().join(BRIDGE);
        std::fs::write(&app, b"test app").unwrap();
        assert!(setup_for(&app, "local", false).is_none());
        std::fs::write(&bridge, b"test bridge").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert!(setup_for(&app, "local", false).is_none());
            std::fs::set_permissions(bridge, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let config = setup_for(&app, "socket \"quotes\"\\slash\n🦀\u{7f}", false).unwrap();
        assert!(config.starts_with("[mcp_servers.keyboard_helper]\ncommand = "));
        assert!(config.contains(r#"args = ["--endpoint", "socket \"quotes\"\\slash\n🦀\u007F"]"#));
        assert!(config.contains(r#"env_vars = ["KEYBOARD_HELPER_MCP_TOKEN"]"#));
        assert!(setup_for(Path::new("application"), "local", false).is_none());
        let qa = setup_for(&app, "local", true).unwrap();
        assert!(qa.starts_with("[mcp_servers.keyboard_helper_qa]\ncommand = "));
    }

    #[test]
    fn native_settings_and_credential_wire_responses_are_not_channel_objects() {
        use tauri::ipc::{InvokeResponseBody, IpcResponse};
        fn scalar(value: String) -> String {
            let InvokeResponseBody::Json(encoded) = value.body().unwrap() else {
                panic!("expected a JSON string response");
            };
            assert!(encoded.starts_with('"'));
            serde_json::from_str(&encoded).unwrap()
        }
        let wire = ConnectionView {
            status: SettingsStatus {
                enabled: false,
                modules: vec![],
                note_folder_uuids: vec![],
                has_credential: false,
                endpoint: None,
                endpoint_error: None,
                trusted_writes_enabled: false,
                write_review: None,
            },
            folders: vec![],
            folders_truncated: false,
            language: "ru",
            platform: "linux",
            setup: None,
            portable_qa: false,
        }
        .into_wire()
        .unwrap();
        let view: serde_json::Value = serde_json::from_str(&scalar(wire)).unwrap();
        assert_eq!(view["language"], "ru");
        assert_eq!(view["status"]["has_credential"], false);
        assert!(view.get("token").is_none());
        assert!(view.get("portable_qa").is_none());
        let fake = "0".repeat(64);
        assert!(scalar(fake.clone()) == fake);
    }
}
