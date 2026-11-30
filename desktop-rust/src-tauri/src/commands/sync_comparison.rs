//! Narrow conflict-inspector API, exclusively for the bundled local document.
use crate::{
    db::DbState,
    sync::{comparison, live_comparison, resolution},
};
use serde_json::Value;
use tauri::{AppHandle, Emitter, Manager, State, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

const LABEL: &str = "sync_comparison";
const DOC: &str = "/sync-comparison.html";
pub(crate) const POLICY:&str="default-src 'none'; script-src 'self'; style-src 'self'; connect-src ipc: http://ipc.localhost https://ipc.localhost; frame-src 'none'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'; object-src 'none'";

pub(crate) fn asset(path: &str) -> Option<(&'static str, &'static [u8])> {
    match path {
        "sync-comparison.html" => Some((
            "text/html; charset=utf-8",
            include_bytes!("../../../src/sync-comparison.html"),
        )),
        "sync-comparison/view.js" => Some((
            "text/javascript; charset=utf-8",
            include_bytes!("../../../src/sync-comparison/view.js"),
        )),
        "sync-comparison/view.css" => Some((
            "text/css; charset=utf-8",
            include_bytes!("../../../src/sync-comparison/view.css"),
        )),
        _ => None,
    }
}
fn local_document(url: &tauri::Url) -> bool {
    #[cfg(windows)]
    let origin = ("http", Some("khapp.localhost"));
    #[cfg(not(windows))]
    let origin = ("khapp", Some("localhost"));
    (url.scheme(), url.host_str()) == origin
        && url.path() == DOC
        && url.query().is_none()
        && url.fragment().is_none()
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
}
#[tauri::command]
pub async fn open_sync_comparison(app: AppHandle) -> Result<(), String> {
    if let Some(window) = app.get_webview_window(LABEL) {
        window.show().map_err(|e| e.to_string())?;
        window.unminimize().map_err(|e| e.to_string())?;
        return window.set_focus().map_err(|e| e.to_string());
    }
    let url = "khapp://localhost/sync-comparison.html"
        .parse()
        .map_err(|_| "Invalid comparison page")?;
    WebviewWindowBuilder::new(&app, LABEL, WebviewUrl::CustomProtocol(url))
        .title("Sync conflicts")
        .inner_size(960.0, 680.0)
        .min_inner_size(420.0, 320.0)
        .on_navigation(|url| {
            local_document(url) || url.as_str() == "khapp://localhost/sync-comparison.html"
        })
        .on_new_window(|_, _| tauri::webview::NewWindowResponse::Deny)
        .build()
        .map_err(|e| e.to_string())?;
    Ok(())
}
fn inspector(window: &WebviewWindow) -> Result<String, String> {
    if window.label() != LABEL || !window.url().is_ok_and(|url| local_document(&url)) {
        return Err("Use the local sync comparison window".into());
    }
    Ok(hostname::get()
        .map_err(|_| "Computer identity unavailable")?
        .to_string_lossy()
        .into_owned())
}
#[tauri::command]
pub fn read_sync_comparison(
    window: WebviewWindow,
    state: State<DbState>,
    id: Option<i64>,
    before: Option<i64>,
    context: Option<String>,
    probe: Option<bool>,
) -> Result<Value, String> {
    let computer = inspector(&window)?;
    let conn = state.lock_recover();
    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    comparison::read_scoped(
        &tx,
        &computer,
        id,
        before,
        context.as_deref(),
        probe.unwrap_or(false),
    )
}

#[tauri::command]
pub async fn fetch_sync_comparison(
    window: WebviewWindow,
    state: State<'_, DbState>,
    id: i64,
    context: String,
) -> Result<Value, String> {
    let computer = inspector(&window)?;
    live_comparison::run(&state.0, &computer, id, &context, None).await
}
#[tauri::command]
pub async fn accept_sync_comparison(
    window: WebviewWindow,
    state: State<'_, DbState>,
    id: i64,
    context: String,
    proof: String,
) -> Result<Value, String> {
    let computer = inspector(&window)?;
    if proof.len() != 64 {
        return Err("Check current versions again.".into());
    }
    let result = live_comparison::run(&state.0, &computer, id, &context, Some(&proof)).await?;
    let _ = window
        .app_handle()
        .emit("sync-resolution-changed", &result["kind"]);
    Ok(result)
}
#[tauri::command]
pub fn restore_sync_comparison(
    window: WebviewWindow,
    state: State<DbState>,
    id: i64,
    context: String,
    archive: i64,
) -> Result<Value, String> {
    let computer = inspector(&window)?;
    let result = resolution::restore(&state.lock_recover(), &computer, id, &context, archive)?;
    if result["created"] == true {
        let _ = window
            .app_handle()
            .emit("sync-resolution-changed", &result["kind"]);
    }
    Ok(result)
}

pub(crate) fn restrict<R: tauri::Runtime>(
    handler: impl Fn(tauri::ipc::Invoke<R>) -> bool + Send + Sync + 'static,
) -> impl Fn(tauri::ipc::Invoke<R>) -> bool + Send + Sync + 'static {
    move |invoke| {
        if invoke.message.webview().label() == LABEL
            && !matches!(
                invoke.message.command(),
                "read_sync_comparison"
                    | "fetch_sync_comparison"
                    | "accept_sync_comparison"
                    | "restore_sync_comparison"
            )
        {
            invoke
                .resolver
                .reject("Unavailable in the sync comparison window");
            return true;
        }
        handler(invoke)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn comparison_reader_rejects_a_network_origin_and_other_pages() {
        #[cfg(not(windows))]
        assert!(!local_document(
            &"http://khapp.localhost/sync-comparison.html"
                .parse()
                .unwrap()
        ));
        #[cfg(windows)]
        assert!(!local_document(
            &"khapp://localhost/sync-comparison.html".parse().unwrap()
        ));
        for url in [
            "https://example.test/sync-comparison.html",
            "khapp://localhost/index.html",
            "http://khapp.localhost:9981/sync-comparison.html",
        ] {
            assert!(!local_document(&url.parse().unwrap()));
        }
    }
}
