use super::*;
use tauri::ipc::Origin;

#[test]
fn qa_shell_context_drops_production_windows_permissions_and_identity() {
    let mut normal: Context<Wry> = tauri::generate_context!();
    assert_eq!(normal.config().identifier, "com.keyboard-helper.app");
    assert_eq!(normal.config().product_name.as_deref(), Some("Keyboard Helper"));
    assert!(normal.config().app.windows.iter().any(|config| config.label == "main"));
    assert!(normal.runtime_authority_mut().resolve_access(
        "plugin:window|show", "main", "main", &Origin::Local,
    ).is_some());

    let id = "com.keyboard-helper.qa.12345678-9abc-4def-8123-456789abcdef";
    let mut context = qa_context();
    prepare_context(&mut context, id);
    assert_eq!(context.config().identifier, id);
    assert_eq!(context.config().product_name.as_deref(), Some("Keyboard Helper QA"));
    assert_eq!(context.package_info().name, "Keyboard Helper QA");
    assert!(context.config().app.windows.is_empty());
    assert!(context.config().plugins.0.is_empty());
    assert!(context.assets().iter().next().is_none());
    for label in ["qa_dashboard", "mcp_settings", "main"] {
        for command in [
            "plugin:window|show", "plugin:event|listen", "plugin:dialog|open",
            "plugin:shell|execute", "plugin:updater|check",
        ] {
            assert!(context.runtime_authority_mut().resolve_access(
                command, label, label, &Origin::Local,
            ).is_none(), "{label} inherited {command}");
        }
    }
}

#[test]
fn qa_shell_embedded_assets_require_the_dashboard_and_exact_protocol_request() {
    let response = |label, method, uri| {
        dashboard_response(label, &Request::builder().method(method).uri(uri).body(Vec::new()).unwrap())
    };
    let good = response("qa_dashboard", "GET", "khqa://localhost/index.html");
    assert_eq!(good.status(), 200);
    assert_eq!(good.headers()["content-security-policy"], mcp::POLICY);
    assert_eq!(good.headers()["x-frame-options"], "DENY");
    for (label, method, uri) in [
        ("main", "GET", "khqa://localhost/index.html"),
        ("mcp_settings", "GET", "khqa://localhost/dashboard.js"),
        ("qa_dashboard", "POST", "khqa://localhost/index.html"),
        ("qa_dashboard", "GET", "khqa://localhost/index.html?version=1"),
        ("qa_dashboard", "GET", "khqa://localhost:80/index.html"),
        ("qa_dashboard", "GET", "khqa://localhost.example/index.html"),
        ("qa_dashboard", "GET", "khqa://localhost/mcp-settings.html"),
        ("qa_dashboard", "GET", "khapp://localhost/index.html"),
    ] {
        assert_eq!(response(label, method, uri).status(), 404, "{label}: {method} {uri}");
    }
}

#[test]
fn qa_shell_dashboard_uses_only_the_exact_local_document() {
    #[cfg(windows)]
    let origin = "http://khqa.localhost";
    #[cfg(not(windows))]
    let origin = "khqa://localhost";
    let url = |suffix: &str| format!("{origin}/{suffix}").parse::<Url>().unwrap();
    assert!(is_dashboard("qa_dashboard", &url("index.html")));
    for label in ["main", "mcp_settings", "module_fake"] {
        assert!(!is_dashboard(label, &url("index.html")));
    }
    for suffix in ["index.html?query", "index.html#fragment", "other.html", "Index.html", "%69ndex.html"] {
        assert!(!is_dashboard("qa_dashboard", &url(suffix)));
    }
    for url in [
        "https://khqa.localhost/index.html",
        "http://khqa.localhost:6789/index.html",
        "khapp://localhost/index.html",
        "khqa://user@localhost/index.html",
        "khqa://localhost.example/index.html",
    ] {
        assert!(!is_dashboard("qa_dashboard", &url.parse().unwrap()), "{url}");
    }
}

#[test]
fn qa_shell_dashboard_visibility_and_storage_are_explicit() {
    let temp = tempfile::tempdir().unwrap();
    let prepared = temp.path().join("prepared-storage");
    let config = dashboard_config(&prepared);
    assert_eq!(config.label, "qa_dashboard");
    assert_eq!(config.title, "Keyboard Helper QA · Загрузка…");
    let response = dashboard_response(
        "qa_dashboard",
        &Request::get("khqa://localhost/index.html").body(Vec::new()).unwrap(),
    );
    let html = std::str::from_utf8(response.body()).unwrap();
    let (_, title_and_rest) = html.split_once("<title>").unwrap();
    let (page_title, _) = title_and_rest.split_once("</title>").unwrap();
    assert_eq!(page_title, config.title, "static HTML is not readiness evidence");
    assert!(config.visible && config.incognito);
    assert_eq!(config.devtools, Some(false));
    assert_eq!(config.data_directory, Some(prepared));
    assert_eq!((config.width, config.height), (900.0, 600.0));
}

#[test]
fn qa_shell_rejects_argument_and_browser_environment_overrides() {
    assert!(check_startup([], [OsString::from("UNRELATED_ENV")]).is_ok());
    assert!(check_startup([OsString::from("--profile")], []).is_err());
    for key in [
        "WEBVIEW2_USER_DATA_FOLDER", "webview2_browser_executable_folder",
        "WebView2_Additional_Browser_Arguments", "WEBVIEW2_RELEASE_CHANNEL_PREFERENCE",
        "CHROME_REMOTE_DESKTOP_SESSION", "TAURI_CONFIG",
    ] {
        assert!(check_startup([], [OsString::from(key)]).is_err(), "{key}");
    }
}

#[tokio::test]
async fn qa_shell_exit_closes_a_real_runtime() {
    let db = rusqlite::Connection::open_in_memory().unwrap();
    crate::db::run_migrations(&db).unwrap();
    let runtime = Runtime::new(std::sync::Arc::new(crate::db::DbState::new(db)), None);
    assert!(runtime.reconcile().await.is_ok());
    assert!(stop_on_exit(RunEvent::Ready, &runtime).is_none());
    assert!(runtime.reconcile().await.is_ok(), "readiness must not stop MCP");
    stop_on_exit(RunEvent::Exit, &runtime).unwrap().await;
    assert!(runtime.reconcile().await.is_err(), "native exit must stop MCP");
}

#[cfg(not(windows))]
#[test]
fn qa_shell_is_typechecked_but_not_launched_on_other_systems() {
    // Keep the actual Tauri builder, not a Linux fake, in this test build.
    let _: fn(Session) -> Result<(), &'static str> = run_with;
    assert_eq!(super::super::run(), Err("Portable QA is available only on Windows"));
}
