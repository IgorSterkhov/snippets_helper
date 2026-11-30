use crate::db::{queries, DbState};
use crate::sync::{coordinator::{self, Mode}, https_client};
use std::time::Duration;
use serde_json::{json, Value};
use tauri::State;

#[tauri::command]
pub async fn trigger_sync(
    state: State<'_, DbState>,
    report_paused: Option<bool>,
    item_type: Option<String>,
    item_uuid: Option<String>,
) -> Result<Value, String> {
    let computer_id = hostname::get()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();

    let required = match (item_type.as_deref(), item_uuid) {
        (None, None) => None,
        (Some("note"), Some(u)) if !u.is_empty() => Some(("notes", u)),
        (Some("shortcut"), Some(u)) if !u.is_empty() => Some(("shortcuts", u)),
        _ => return Err("Invalid sync prerequisite".into()),
    };
    let mode = if required.is_some() || report_paused == Some(true) {
        Mode::Report { full: false, required }
    } else {
        Mode::PushPull
    };
    coordinator::request(&state.0, &computer_id, mode).await
}

#[tauri::command]
pub async fn register_sync(
    state: State<'_, DbState>,
    api_url: String,
    name: String,
) -> Result<Value, String> {
    let computer_id = hostname::get()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();

    let ca_cert = {
        let conn = state.lock_recover();
        queries::get_setting(&conn, &computer_id, "sync_ca_cert").map_err(|e| e.to_string())?
    };
    let client = https_client(&api_url, ca_cert.as_deref(), Duration::from_secs(30))?;
    let url = format!("{}/v1/auth/register", api_url.trim_end_matches('/'));

    let resp = client
        .post(&url)
        .json(&serde_json::json!({"name": name}))
        .send()
        .await
        .map_err(|e| format!("request failed: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status()));
    }

    let data: Value = resp
        .json()
        .await
        .map_err(|e| format!("parse response: {e}"))?;
    Ok(data)
}

#[tauri::command]
pub async fn check_sync_health(state: State<'_, DbState>, api_url: String) -> Result<bool, String> {
    let computer_id = hostname::get().unwrap_or_default().to_string_lossy().to_string();
    let ca_cert = {
        let conn = state.lock_recover();
        queries::get_setting(&conn, &computer_id, "sync_ca_cert").map_err(|e| e.to_string())?
    };
    let client = https_client(&api_url, ca_cert.as_deref(), Duration::from_secs(5))?;
    let url = format!("{}/v1/health", api_url.trim_end_matches('/'));

    match client.get(&url).send().await {
        Ok(resp) => Ok(resp.status().is_success()),
        Err(_) => Ok(false),
    }
}

#[tauri::command]
pub async fn check_for_update(state: State<'_, DbState>) -> Result<Value, String> {
    let current_version = env!("CARGO_PKG_VERSION").to_string();

    // Read GitHub token from settings (needed for private repos)
    let github_token = {
        let computer_id = hostname::get()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        let conn = state.lock_recover();
        queries::get_setting(&conn, &computer_id, "github_token").map_err(|e| e.to_string())?
    };

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .danger_accept_invalid_certs(true)
        .user_agent("KeyboardHelper")
        .build()
        .map_err(|e| format!("build http client: {e}"))?;

    // Use GitHub API to list recent releases. We iterate because /releases/latest
    // returns the most recent release overall, which for us may be a frontend-only
    // `f-*` tag without native installers. We want the newest release whose tag
    // starts with `v` AND has a native asset for our platform.
    let api_url = "https://api.github.com/repos/IgorSterkhov/snippets_helper/releases?per_page=30";
    let mut req = client.get(api_url);
    if let Some(ref token) = github_token {
        req = req.bearer_auth(token);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| format!("GitHub API request failed: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!("GitHub API returned HTTP {}", resp.status()));
    }

    let releases: Vec<Value> = resp
        .json()
        .await
        .map_err(|e| format!("parse GitHub response: {e}"))?;

    let platform_suffix = if cfg!(target_os = "windows") {
        "x64-setup.exe"
    } else if cfg!(target_os = "macos") {
        "aarch64.dmg"
    } else {
        "amd64.AppImage"
    };

    // Pick the most recent v* release whose platform asset exists.
    let mut tag = String::new();
    let mut html_url = String::new();
    let mut download_url = String::new();
    let mut asset_ready = false;
    let mut latest_v_tag_without_asset: Option<String> = None;
    for rel in &releases {
        let raw_tag = rel.get("tag_name").and_then(|v| v.as_str()).unwrap_or("");
        if !raw_tag.starts_with('v') {
            continue; // skip f-* and other non-native tags
        }
        let stripped = raw_tag.trim_start_matches('v').to_string();
        if tag.is_empty() {
            tag = stripped.clone();
            html_url = rel
                .get("html_url")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            download_url = html_url.clone();
        }
        if let Some(assets) = rel.get("assets").and_then(|v| v.as_array()) {
            for asset in assets {
                if let Some(name) = asset.get("name").and_then(|v| v.as_str()) {
                    if name.ends_with(platform_suffix) {
                        tag = stripped.clone();
                        html_url = rel
                            .get("html_url")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        download_url = asset
                            .get("browser_download_url")
                            .and_then(|v| v.as_str())
                            .unwrap_or(&html_url)
                            .to_string();
                        asset_ready = true;
                        break;
                    }
                }
            }
        }
        if asset_ready {
            break;
        }
        // Remember the newest v-tag even if the asset isn't ready yet (build in progress)
        if latest_v_tag_without_asset.is_none() {
            latest_v_tag_without_asset = Some(stripped);
        }
    }
    // Fallback: if no v-tag has the asset, at least report what's newest.
    if tag.is_empty() {
        if let Some(t) = latest_v_tag_without_asset {
            tag = t;
        }
    }

    let has_update = version_is_newer(&current_version, &tag);

    Ok(json!({
        "current_version": current_version,
        "latest_version": tag,
        "has_update": has_update && asset_ready,
        "download_url": download_url,
        "build_in_progress": has_update && !asset_ready,
    }))
}

#[tauri::command]
pub async fn force_full_sync(state: State<'_, DbState>, report_paused: Option<bool>) -> Result<Value, String> {
    let computer_id = hostname::get()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();

    let mode = if report_paused == Some(true) {
        Mode::Report { full: true, required: None }
    } else {
        Mode::FullPull
    };
    coordinator::request(&state.0, &computer_id, mode).await
}

#[tauri::command]
pub async fn debug_sync(state: State<'_, DbState>) -> Result<Value, String> {
    let computer_id = hostname::get()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();

    let (api_url, api_key, ca_cert) = {
        let conn = state.lock_recover();
        let url =
            queries::get_setting(&conn, &computer_id, "sync_api_url").map_err(|e| e.to_string())?;
        let key =
            queries::get_setting(&conn, &computer_id, "sync_api_key").map_err(|e| e.to_string())?;
        let cert =
            queries::get_setting(&conn, &computer_id, "sync_ca_cert").map_err(|e| e.to_string())?;
        (url, key, cert)
    };

    let url = match api_url {
        Some(u) => u,
        None => return Ok(json!({"error": "sync_api_url not configured"})),
    };
    let key = match api_key {
        Some(k) => k,
        None => return Ok(json!({"error": "sync_api_key not configured"})),
    };

    // Check auth
    let http = https_client(&url, ca_cert.as_deref(), Duration::from_secs(10))?;

    let auth_resp = http
        .get(format!("{}/v1/auth/me", url.trim_end_matches('/')))
        .bearer_auth(&key)
        .send()
        .await
        .map_err(|e| format!("auth request: {e}"))?;
    let auth_status = auth_resp.status().as_u16();
    let auth_body: Value = auth_resp.json().await.unwrap_or(json!(null));

    // Try pull with CURRENT last_sync_at
    let last_sync = {
        let conn = state.lock_recover();
        queries::get_setting(&conn, &computer_id, "last_sync_at").map_err(|e| e.to_string())?
    };

    let pull_resp = http
        .post(format!("{}/v1/sync/pull", url.trim_end_matches('/')))
        .bearer_auth(&key)
        .json(&json!({"last_sync_at": last_sync}))
        .send()
        .await
        .map_err(|e| format!("pull request: {e}"))?;
    let pull_status = pull_resp.status().as_u16();
    let pull_body: Value = pull_resp.json().await.unwrap_or(json!(null));

    // Also try FULL pull (last_sync_at = null) to see what server would return
    let full_pull_resp = http
        .post(format!("{}/v1/sync/pull", url.trim_end_matches('/')))
        .bearer_auth(&key)
        .json(&json!({"last_sync_at": null}))
        .send()
        .await
        .map_err(|e| format!("full pull request: {e}"))?;
    let full_pull_status = full_pull_resp.status().as_u16();
    let full_pull_body: Value = full_pull_resp.json().await.unwrap_or(json!(null));

    // Count local rows
    let local_counts = {
        let conn = state.lock_recover();
        let mut counts = serde_json::Map::new();
        for table in &[
            "shortcuts",
            "note_folders",
            "notes",
            "sql_table_analyzer_templates",
            "sql_macrosing_templates",
            "obfuscation_mappings",
            "task_categories",
            "task_statuses",
            "tasks",
            "task_checkboxes",
            "task_links",
            "finance_plans",
            "finance_items",
        ] {
            let count: i64 = conn
                .query_row(&format!("SELECT COUNT(*) FROM {}", table), [], |row| {
                    row.get(0)
                })
                .unwrap_or(0);
            counts.insert(table.to_string(), json!(count));
        }
        counts
    };

    // Summarize pull response
    let mut pull_summary = serde_json::Map::new();
    if let Some(changes) = pull_body.get("changes").and_then(|v| v.as_object()) {
        for (table, rows) in changes {
            let count = rows.as_array().map(|a| a.len()).unwrap_or(0);
            pull_summary.insert(table.clone(), json!(count));
        }
    }

    // Summarize full pull
    let mut full_pull_summary = serde_json::Map::new();
    if let Some(changes) = full_pull_body.get("changes").and_then(|v| v.as_object()) {
        for (table, rows) in changes {
            let count = rows.as_array().map(|a| a.len()).unwrap_or(0);
            full_pull_summary.insert(table.clone(), json!(count));
        }
    }

    Ok(json!({
        "computer_id": computer_id,
        "api_url": url,
        "api_key_prefix": &key[..8.min(key.len())],
        "last_sync_at": last_sync,
        "auth": {"status": auth_status, "body": auth_body},
        "pull_incremental": {"status": pull_status, "rows_received": pull_summary, "server_time": pull_body.get("server_time")},
        "pull_full": {"status": full_pull_status, "rows_available": full_pull_summary},
        "local_row_counts": local_counts,
    }))
}

/// Compare semver strings: returns true if `latest` is strictly newer than `current`.
fn version_is_newer(current: &str, latest: &str) -> bool {
    let parse =
        |s: &str| -> Vec<u64> { s.split('.').filter_map(|p| p.parse::<u64>().ok()).collect() };
    let c = parse(current);
    let l = parse(latest);
    for i in 0..c.len().max(l.len()) {
        let cv = c.get(i).copied().unwrap_or(0);
        let lv = l.get(i).copied().unwrap_or(0);
        if lv > cv {
            return true;
        }
        if lv < cv {
            return false;
        }
    }
    false
}
