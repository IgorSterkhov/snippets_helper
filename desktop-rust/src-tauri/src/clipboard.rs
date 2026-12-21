use arboard::Clipboard;

pub(crate) fn external_url(input: &str, web_only: bool) -> Result<tauri::Url, String> {
    let invalid = || "Expected an external HTTP or HTTPS URL".to_owned();
    if input.trim() != input || input.chars().any(char::is_control) {
        return Err(invalid());
    }
    let (_, address) = input.split_once(':').ok_or_else(invalid)?;
    let parsed = tauri::Url::parse(input).map_err(|_| invalid())?;
    match parsed.scheme() {
        "http" | "https" if address.strip_prefix("//").is_some_and(|host| {
            !host.starts_with(['/', '\\'])
        }) && parsed.host_str().is_some_and(|host| !matches!(host.trim_end_matches('.'),
            "khapp.localhost" | "khmcp.localhost" | "tauri.localhost" | "ipc.localhost")) => Ok(parsed),
        "mailto" | "tel" if !web_only && !parsed.has_host() && !parsed.path().is_empty() => Ok(parsed),
        _ => Err(if web_only { invalid() } else { "Unsupported external link".into() }),
    }
}

#[tauri::command]
pub fn open_url(url: String) -> Result<(), String> {
    let parsed = external_url(&url, false)?;
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};
        let url: Vec<u16> = parsed.as_str().encode_utf16().chain([0]).collect();
        let verb: Vec<u16> = "open".encode_utf16().chain([0]).collect();
        // The URL is lpFile data for the platform handler, not a command line.
        let result = unsafe { ShellExecuteW(std::ptr::null_mut(), verb.as_ptr(), url.as_ptr(),
            std::ptr::null(), std::ptr::null(), SW_SHOWNORMAL) };
        if result as isize <= 32 { return Err("Could not open the external link".into()); }
    }
    #[cfg(target_os = "macos")]
    std::process::Command::new("open").arg(parsed.as_str()).spawn().map_err(|e| e.to_string())?;
    #[cfg(target_os = "linux")]
    std::process::Command::new("xdg-open").arg(parsed.as_str()).spawn().map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
pub fn copy_to_clipboard(text: String) -> Result<(), String> {
    let mut clipboard = Clipboard::new().map_err(|e| e.to_string())?;
    clipboard.set_text(text).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn read_clipboard() -> Result<String, String> {
    let mut clipboard = Clipboard::new().map_err(|e| e.to_string())?;
    clipboard.get_text().map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::external_url;

    #[test]
    fn external_links_parse_utf8_without_launching_or_accepting_local_app_urls() {
        let ordinary = external_url("https://example.test/путь/🧪?x=1&y=2", true).unwrap();
        assert_eq!(ordinary.host_str(), Some("example.test"));
        assert!(ordinary.path().ends_with("%F0%9F%A7%AA"));
        for value in ["mailto:someone@example.test", "tel:+1000"] {
            assert!(external_url(value, false).is_ok());
            assert!(external_url(value, true).is_err());
        }
        for value in ["not a URL", "http:", "https:example.test", "http:///example.test",
            "https://example.test/line\nbreak", "file:///example", "javascript:void(0)",
            "mailto:", "khapp://localhost/index.html", "http://khapp.localhost/index.html",
            "https://KHMCP.localhost./mcp-settings.html", "http://tauri.localhost", "https://ipc.localhost"] {
            assert!(external_url(value, false).is_err(), "accepted a non-external link");
        }
    }
}
