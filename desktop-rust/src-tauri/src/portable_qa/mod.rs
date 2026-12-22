//! Standalone, opt-in portable QA shell.

#[cfg(any(windows, test))]
mod shell {
    use std::{
        ffi::OsString,
        future::Future,
        path::Path,
    };
    use tauri::{
        http::{Method, Request, Response, Uri},
        image::Image,
        utils::{assets::EmbeddedAssets, config::WindowConfig},
        Context, Manager, RunEvent, Url, WebviewUrl, WebviewWindow, WebviewWindowBuilder, Wry,
    };

    use crate::{
        agent::{qa_profile::Session, runtime::Runtime},
        commands::agent as mcp,
        tray,
    };

    const TITLE: &str = "Keyboard Helper QA";
    const LOADING_TITLE: &str = "Keyboard Helper QA · Загрузка…";
    const LABEL: &str = "qa_dashboard";
    const URI: &str = "khqa://localhost/index.html";
    const SNAPSHOT_ERROR: &str = "Could not read the QA snapshot";
    #[cfg(windows)]
    const DOCUMENT: &str = "http://khqa.localhost/index.html";
    #[cfg(not(windows))]
    const DOCUMENT: &str = URI;

    fn qa_context() -> Context<Wry> {
        // The two custom scheme handlers are the sole asset providers. Do
        // not embed the ordinary app frontend in the portable executable.
        tauri::generate_context!(assets = EmbeddedAssets::new(Default::default(), &[], Default::default()))
    }

    fn prepare_context(context: &mut Context<Wry>, identifier: &str) {
        let config = context.config_mut();
        config.identifier = identifier.into();
        config.product_name = Some(TITLE.into());
        config.app.windows.clear();
        config.app.tray_icon = None;
        config.app.security = Default::default();
        config.plugins.0.clear();
        config.bundle = Default::default();
        config.bundle.active = false;
        // Config capability settings alone do not remove the resolved ACL
        // generated from the production capability manifests.
        *context.runtime_authority_mut() =
            tauri::runtime_authority!(Default::default(), Default::default());
        context.package_info_mut().name = TITLE.into();
        context.set_default_window_icon(Some(qa_icon()));
    }

    fn dashboard_config(webview_dir: &Path) -> WindowConfig {
        WindowConfig {
            label: LABEL.into(),
            title: LOADING_TITLE.into(),
            url: WebviewUrl::CustomProtocol(URI.parse().expect("fixed QA dashboard URL")),
            width: 900.0,
            height: 600.0,
            min_width: Some(360.0),
            min_height: Some(320.0),
            visible: true,
            incognito: true,
            devtools: Some(false),
            drag_drop_enabled: false,
            data_directory: Some(webview_dir.to_path_buf()),
            ..Default::default()
        }
    }

    pub(crate) fn is_dashboard(label: &str, url: &Url) -> bool {
        label == LABEL && url.as_str() == DOCUMENT
    }

    pub(crate) fn fixed_scheme_origin(uri: &Uri, scheme: &str) -> bool {
        // Wry converts its Windows HTTP workaround back into the custom URI
        // before delivering the request. Never accept a remote host or port.
        uri.scheme_str() == Some(scheme)
            && uri.authority().is_some_and(|authority| authority.as_str() == "localhost")
    }

    fn dashboard_response(label: &str, request: &Request<Vec<u8>>) -> Response<Vec<u8>> {
        let uri = request.uri();
        let asset: Option<(&str, &[u8])> = if label == LABEL
            && request.method() == Method::GET
            && fixed_scheme_origin(uri, "khqa")
            && uri.query().is_none()
        {
            match uri.path() {
                "/index.html" => Some(("text/html; charset=utf-8", include_bytes!("index.html"))),
                "/dashboard.js" => Some(("text/javascript; charset=utf-8", include_bytes!("dashboard.js"))),
                "/dashboard.css" => Some(("text/css; charset=utf-8", include_bytes!("dashboard.css"))),
                _ => None,
            }
        } else {
            None
        };
        mcp::embed_response(asset)
    }

    #[tauri::command]
    async fn qa_snapshot(window: WebviewWindow) -> Result<String, &'static str> {
        if !window.url().is_ok_and(|url| is_dashboard(window.label(), &url)) {
            return Err(SNAPSHOT_ERROR);
        }
        // Use the scalar IPC path, like the existing settings responses.
        // Session caps the number of records and both strings in each.
        let app = window.app_handle().clone();
        tokio::task::spawn_blocking(move || {
            let session = app.try_state::<Session>().ok_or(SNAPSHOT_ERROR)?;
            serde_json::to_string(&session.snapshot()?).map_err(|_| SNAPSHOT_ERROR)
        })
        .await
        .map_err(|_| SNAPSHOT_ERROR)?
    }

    fn check_startup(
        args: impl IntoIterator<Item = OsString>,
        environment: impl IntoIterator<Item = OsString>,
    ) -> Result<(), &'static str> {
        if args.into_iter().next().is_some() {
            return Err("Portable QA does not accept arguments");
        }
        for key in environment {
            let key = key.to_string_lossy().to_ascii_uppercase();
            if ["WEBVIEW2_", "CHROME_", "CHROMIUM_", "EDGE_", "TAURI_"]
                .iter()
                .any(|prefix| key.starts_with(prefix))
            {
                return Err("Portable QA cannot run with a browser or Tauri override");
            }
        }
        Ok(())
    }

    fn stop_on_exit(event: RunEvent, runtime: &Runtime) -> Option<impl Future<Output = ()> + '_> {
        matches!(event, RunEvent::Exit).then(|| runtime.stop())
    }

    fn qa_icon() -> Image<'static> {
        // Four corner marks around a sample cell, matching the QA session
        // mark on the dashboard. Use an embedded RGBA pattern, not a file.
        let mut pixels = Vec::with_capacity(32 * 32 * 4);
        for y in 0..32 {
            for x in 0..32 {
                let i = x.min(31 - x);
                let j = y.min(31 - y);
                let color = if i < 2 || j < 2 || i + j < 7 {
                    [0, 0, 0, 0]
                } else if (7..14).contains(&i) && (7..14).contains(&j) && (i < 9 || j < 9) {
                    [255, 255, 255, 255]
                } else if i >= 13 && j >= 13 {
                    [149, 233, 217, 255]
                } else {
                    [4, 103, 95, 255]
                };
                pixels.extend_from_slice(&color);
            }
        }
        Image::new_owned(pixels, 32, 32)
    }

    pub(super) fn run_with(session: Session) -> Result<(), &'static str> {
        let mut context = qa_context();
        prepare_context(&mut context, session.identifier());
        let db = session.db.clone();
        let runtime = session.runtime();
        let mut config = dashboard_config(session.webview_dir());
        const START_ERROR: &str = "Could not start the portable QA window or tray";
        let app = mcp::register_settings_protocol(tauri::Builder::default())
            .manage(session)
            .manage(db)
            .manage(runtime)
            .register_uri_scheme_protocol("khqa", |ctx, request| dashboard_response(ctx.webview_label(), &request))
            .invoke_handler(mcp::restrict(tauri::generate_handler![
                qa_snapshot,
                mcp::open_mcp_settings,
                mcp::agent_get_settings,
                mcp::agent_set_settings,
                mcp::agent_rotate_credential,
                mcp::agent_rotate_write_credential,
                mcp::agent_revoke_credential,
                mcp::agent_list_operations,
                mcp::agent_get_operation,
                mcp::agent_mark_seen,
                mcp::agent_undo_operation,
                mcp::agent_undo_record,
            ]))
            .setup(move |app| {
                let runtime = app.state::<Runtime>();
                let status = tauri::async_runtime::block_on(runtime.reconcile())
                    .map_err(|_| START_ERROR)?;
                if status.endpoint.is_some() || status.endpoint_error.is_some() {
                    tauri::async_runtime::block_on(runtime.stop());
                    return Err(START_ERROR.into());
                }
                // from_config resolves paths as relative; pass the exact
                // guarded absolute directory only to data_directory().
                let directory = config.data_directory.take().ok_or(START_ERROR)?;
                WebviewWindowBuilder::from_config(app, &config)?
                    .data_directory(directory)
                    .on_navigation(|url| url.as_str() == DOCUMENT || url.as_str() == URI)
                    .on_new_window(|_, _| tauri::webview::NewWindowResponse::Deny)
                    .on_document_title_changed(|window, title| {
                        // This callback belongs only to the dashboard builder,
                        // which can load only the embedded document. Do not query
                        // the WebView URL synchronously in a WebView callback.
                        if window.label() == LABEL {
                            let title = match title.as_str() {
                                TITLE => TITLE,
                                LOADING_TITLE => LOADING_TITLE,
                                _ => return,
                            };
                            let _ = window.set_title(title);
                        }
                    })
                    .build()?;
                tray::create_tray_for(app, LABEL)
            })
            .on_window_event(|window, event| {
                if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                    if window.label() == LABEL {
                        api.prevent_close();
                        let _ = window.hide();
                    }
                }
            })
            .build(context)
            .map_err(|_| START_ERROR)?;
        app.run(|app, event| {
            let runtime = app.state::<Runtime>();
            if let Some(stop) = stop_on_exit(event, &runtime) {
                tauri::async_runtime::block_on(stop);
            };
        });
        Ok(())
    }

    #[cfg(windows)]
    pub(super) fn launch() -> Result<(), &'static str> {
        check_startup(std::env::args_os().skip(1), std::env::vars_os().map(|(key, _)| key))?;
        let exe = std::env::current_exe().map_err(|_| "Could not locate the QA executable")?;
        if exe.file_name().and_then(|name| name.to_str()) != Some("keyboard-helper-qa.exe")
            || mcp::verified_bridge(&exe).is_none()
        {
            return Err("Portable QA requires keyboard-helper-qa.exe beside keyboard-helper-mcp.exe");
        }
        run_with(Session::new()?)
    }

    #[cfg(test)]
    mod tests {
        include!("tests.rs");
    }
}

#[cfg(any(windows, test))]
pub(crate) use shell::{fixed_scheme_origin, is_dashboard};

pub fn run() -> Result<(), &'static str> {
    #[cfg(windows)]
    {
        std::panic::set_hook(Box::new(|_| eprintln!("Portable QA stopped unexpectedly")));
        shell::launch()
    }
    #[cfg(not(windows))]
    Err("Portable QA is available only on Windows")
}
