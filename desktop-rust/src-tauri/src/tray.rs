use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::menu::{Menu, MenuItem};
use tauri::Manager;

pub fn create_tray(app: &tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    create_tray_for(app, "main")
}

pub(crate) fn create_tray_for(
    app: &tauri::App,
    primary: &'static str,
) -> Result<(), Box<dyn std::error::Error>> {
    let show = MenuItem::with_id(app, "show", "Открыть", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Выход", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show, &quit])?;

    let mut builder = TrayIconBuilder::new();
    if primary != "main" {
        builder = builder.tooltip(app.package_info().name.as_str());
    }
    builder
        .menu(&menu)
        .icon(app.default_window_icon().unwrap().clone())
        .show_menu_on_left_click(false)
        .on_menu_event(move |app, event| {
            match event.id.as_ref() {
                "show" => show_primary(app, primary),
                "quit" => {
                    app.exit(0);
                }
                _ => {}
            }
        })
        .on_tray_icon_event(move |tray, event| {
            // Left click on tray icon → show/focus window
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_primary(tray.app_handle(), primary);
            }
        })
        .build(app)?;
    Ok(())
}

fn show_primary(app: &tauri::AppHandle, primary: &str) {
    if let Some(window) = app.get_webview_window(primary) {
        let _ = window.show();
        if primary != "main" {
            let _ = window.unminimize();
        }
        let _ = window.set_focus();
    }
}
