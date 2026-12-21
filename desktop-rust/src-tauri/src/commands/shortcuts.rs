use tauri::State;
use crate::db::{DbState, queries, models::{Shortcut, SnippetTag}};
use serde_json;
use crate::agent::{AgentError, RecordKind, ui};

#[tauri::command]
pub fn list_shortcuts(state: State<DbState>) -> Result<Vec<Shortcut>, String> {
    let conn = state.lock_recover();
    queries::list_shortcuts(&conn).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn search_shortcuts(state: State<DbState>, query: String) -> Result<Vec<Shortcut>, String> {
    let conn = state.lock_recover();
    queries::search_shortcuts(&conn, &query).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn create_shortcut(state: State<DbState>, name: String, value: String, description: String, links: String, obsidian_note: Option<String>) -> Result<ui::Created<Shortcut>, AgentError> {
    let mut conn = state.lock_recover();
    let note = obsidian_note.unwrap_or_default();
    ui::create(&mut conn,RecordKind::Snippet,|tx|queries::create_shortcut(tx,&name,&value,&description,&links,&note),|model|model.id)
}

#[tauri::command]
pub fn update_shortcut(state: State<DbState>, id: i64, name: String, value: String, description: String, links: String, obsidian_note: Option<String>, expected_revision:Option<String>) -> Result<ui::Commit, AgentError> {
    let mut conn = state.lock_recover();
    let note = obsidian_note.unwrap_or_default();
    ui::commit(&mut conn,RecordKind::Snippet,id,expected_revision,|tx|queries::update_shortcut(tx,id,&name,&value,&description,&links,&note))
}

#[tauri::command]
pub fn set_shortcut_pinned(state: State<DbState>, id: i64, is_pinned: bool, expected_revision:Option<String>) -> Result<ui::Commit, AgentError> {
    let mut conn = state.lock_recover();
    ui::commit(&mut conn,RecordKind::Snippet,id,expected_revision,|tx|queries::set_shortcut_pinned(tx,id,is_pinned))
}

#[tauri::command]
pub fn reorder_pinned_shortcuts(state: State<DbState>, ids: Vec<i64>, expected_revisions:Option<Vec<ui::ExpectedRevision>>) -> Result<ui::Commit, AgentError> {
    let mut conn = state.lock_recover();
    ui::reordered(&mut conn,RecordKind::Snippet,&ids,expected_revisions,|tx|queries::reorder_pinned_shortcuts(tx,&ids))
}

#[tauri::command]
pub async fn open_link_window(app: tauri::AppHandle, url: String, title: String) -> Result<(), String> {
    use tauri::{Manager, WebviewWindowBuilder, WebviewUrl};
    let parsed_url = crate::clipboard::external_url(&url, true)?;

    // Generate unique window label
    let label = format!("link_{}", url.len() % 1000);

    // If window with this label exists, focus it
    if let Some(window) = app.get_webview_window(&label) {
        window.set_focus().map_err(|e| format!("{e}"))?;
        return Ok(());
    }

    WebviewWindowBuilder::new(&app, &label, WebviewUrl::External(parsed_url))
        .title(&title)
        .inner_size(1024.0, 768.0)
        .on_navigation(|url| crate::clipboard::external_url(url.as_str(), true).is_ok())
        .on_new_window(|_, _| tauri::webview::NewWindowResponse::Deny)
        .build()
        .map_err(|e| format!("{e}"))?;

    Ok(())
}

#[tauri::command]
pub fn delete_shortcut(state: State<DbState>, id: i64, expected_revision:Option<String>) -> Result<ui::Commit, AgentError> {
    let mut conn = state.lock_recover();
    ui::commit(&mut conn,RecordKind::Snippet,id,expected_revision,|tx|queries::delete_shortcut(tx,id))
}

// ── Snippet Tags ────────────────────────────────────────────

#[tauri::command]
pub fn list_snippet_tags(state: State<DbState>) -> Result<Vec<SnippetTag>, String> {
    let conn = state.lock_recover();
    queries::list_snippet_tags(&conn).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn create_snippet_tag(
    state: State<DbState>,
    name: String,
    patterns: String,
    color: String,
    sort_order: i32,
) -> Result<SnippetTag, String> {
    let conn = state.lock_recover();
    queries::create_snippet_tag(&conn, &name, &patterns, &color, sort_order)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn update_snippet_tag(
    state: State<DbState>,
    id: i64,
    name: String,
    patterns: String,
    color: String,
    sort_order: i32,
) -> Result<(), String> {
    let conn = state.lock_recover();
    queries::update_snippet_tag(&conn, id, &name, &patterns, &color, sort_order)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn delete_snippet_tag(state: State<DbState>, id: i64) -> Result<(), String> {
    let conn = state.lock_recover();
    queries::delete_snippet_tag(&conn, id).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn filter_shortcuts(
    state: State<DbState>,
    patterns: Vec<String>,
    query: String,
) -> Result<Vec<Shortcut>, String> {
    let conn = state.lock_recover();
    queries::filter_shortcuts_by_patterns(&conn, &patterns, &query)
        .map_err(|e| e.to_string())
}

// ── Obsidian Integration ───────────────────────────────────

/// List vault directories from the configured Obsidian path
#[tauri::command]
pub fn list_obsidian_vaults(state: State<DbState>) -> Result<Vec<String>, String> {
    let conn = state.lock_recover();
    let computer_id = hostname::get().unwrap_or_default().to_string_lossy().to_string();
    let path = queries::get_setting(&conn, &computer_id, "obsidian_vaults_path")
        .map_err(|e| e.to_string())?
        .unwrap_or_default();
    if path.is_empty() { return Ok(vec![]); }

    let entries = std::fs::read_dir(&path).map_err(|e| e.to_string())?;
    let mut vaults = Vec::new();
    for entry in entries.flatten() {
        if entry.path().is_dir() {
            if entry.path().join(".obsidian").exists() {
                vaults.push(entry.file_name().to_string_lossy().to_string());
            }
        }
    }
    Ok(vaults)
}

/// List folders inside a vault
#[tauri::command]
pub fn list_obsidian_folders(state: State<DbState>, vault: String) -> Result<Vec<String>, String> {
    let conn = state.lock_recover();
    let computer_id = hostname::get().unwrap_or_default().to_string_lossy().to_string();
    let base = queries::get_setting(&conn, &computer_id, "obsidian_vaults_path")
        .map_err(|e| e.to_string())?
        .unwrap_or_default();
    if base.is_empty() { return Err("Obsidian path not configured".into()); }

    let vault_path = std::path::Path::new(&base).join(&vault);
    let mut folders = vec!["(root)".to_string()];
    fn walk(dir: &std::path::Path, prefix: &str, result: &mut Vec<String>) {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if entry.path().is_dir() && !name.starts_with('.') {
                    let full = if prefix.is_empty() { name.clone() } else { format!("{}/{}", prefix, name) };
                    result.push(full.clone());
                    walk(&entry.path(), &full, result);
                }
            }
        }
    }
    walk(&vault_path, "", &mut folders);
    Ok(folders)
}

/// List markdown files inside a vault (recursive)
#[tauri::command]
pub fn list_obsidian_files(state: State<DbState>, vault: String) -> Result<Vec<String>, String> {
    let conn = state.lock_recover();
    let computer_id = hostname::get().unwrap_or_default().to_string_lossy().to_string();
    let base = queries::get_setting(&conn, &computer_id, "obsidian_vaults_path")
        .map_err(|e| e.to_string())?
        .unwrap_or_default();
    if base.is_empty() { return Err("Obsidian path not configured".into()); }

    let vault_path = std::path::Path::new(&base).join(&vault);
    let mut files = Vec::new();
    fn walk_files(dir: &std::path::Path, prefix: &str, result: &mut Vec<String>) {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with('.') { continue; }
                let full = if prefix.is_empty() { name.clone() } else { format!("{}/{}", prefix, name) };
                if entry.path().is_dir() {
                    walk_files(&entry.path(), &full, result);
                } else if name.ends_with(".md") {
                    result.push(full);
                }
            }
        }
    }
    walk_files(&vault_path, "", &mut files);
    files.sort();
    Ok(files)
}

/// Create an Obsidian note from a snippet
#[derive(serde::Serialize)]
pub struct ObsidianNoteCreated {
    pub path: String,
    pub snapshots: Vec<ui::ContentSnapshot>,
}

#[tauri::command]
pub fn create_obsidian_note(
    state: State<DbState>,
    snippet_id: i64,
    vault: String,
    folder: String,
    filename: String,
    expected_revision: Option<String>,
) -> Result<ObsidianNoteCreated, String> {
    let mut conn = state.lock_recover();
    let computer_id = hostname::get().unwrap_or_default().to_string_lossy().to_string();
    let base = queries::get_setting(&conn, &computer_id, "obsidian_vaults_path")
        .map_err(|e| e.to_string())?
        .unwrap_or_default();
    if base.is_empty() { return Err("Obsidian path not configured".into()); }

    // Get snippet data
    let shortcuts = queries::list_shortcuts(&conn).map_err(|e| e.to_string())?;
    let snippet = shortcuts.iter().find(|s| s.id == Some(snippet_id))
        .ok_or("Snippet not found")?;

    // Build note content
    let mut content = format!("# {}\n\n{}\n", snippet.name, snippet.value);
    if !snippet.description.is_empty() {
        content.push_str(&format!("\n---\n\n## Description\n\n{}\n", snippet.description));
    }
    // Add links
    let links: Vec<serde_json::Value> = serde_json::from_str(&snippet.links).unwrap_or_default();
    if !links.is_empty() {
        content.push_str("\n## Links\n\n");
        for link in &links {
            let title = link.get("title").and_then(|v| v.as_str()).unwrap_or("Link");
            let url = link.get("url").and_then(|v| v.as_str()).unwrap_or("");
            content.push_str(&format!("- [{}]({})\n", title, url));
        }
    }

    // Validate the DB witness before external output. Revalidate transactionally
    // at the eventual link write too; a second process may change the snippet.
    let current = ui::snapshot(&mut conn,RecordKind::Snippet,Some(snippet_id),None).map_err(|e|e.message)?;
    if expected_revision.as_deref().is_some_and(|r|r!=current.record.revision)
        || (ui::trusted_writes_enabled(&conn).map_err(|e|e.message)? && expected_revision.is_none()) {
        return Err("Snippet changed or editor has no original revision".into());
    }
    // Write file
    let vault_path = std::path::Path::new(&base).join(&vault);
    let folder_clean = if folder == "(root)" { "" } else { &folder };
    let dir = if folder_clean.is_empty() { vault_path.clone() } else { vault_path.join(folder_clean) };
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;

    let safe_name = filename.replace(['/', '\\', ':', '*', '?', '"', '<', '>', '|'], "_");
    let file_path = dir.join(format!("{}.md", safe_name));
    std::fs::write(&file_path, &content).map_err(|e| e.to_string())?;

    // Build relative path for obsidian_note field: "vault/folder/filename.md"
    let rel = if folder_clean.is_empty() {
        format!("{}/{}.md", vault, safe_name)
    } else {
        format!("{}/{}/{}.md", vault, folder_clean, safe_name)
    };

    // Update snippet's obsidian_note field
    let committed = ui::commit(&mut conn,RecordKind::Snippet,snippet_id,expected_revision,|tx|queries::update_shortcut_obsidian_note(tx,snippet_id,&rel))
        .map_err(|e| format!("File exported to {} but snippet linking failed ({}): {}", file_path.display(), e.code, e.message))?;

    Ok(ObsidianNoteCreated { path: rel, snapshots: committed.snapshots })
}

/// Read an Obsidian note content (markdown)
#[tauri::command]
pub fn read_obsidian_note(state: State<DbState>, note_path: String) -> Result<String, String> {
    let conn = state.lock_recover();
    let computer_id = hostname::get().unwrap_or_default().to_string_lossy().to_string();
    let base = queries::get_setting(&conn, &computer_id, "obsidian_vaults_path")
        .map_err(|e| e.to_string())?
        .unwrap_or_default();
    if base.is_empty() { return Err("Obsidian path not configured".into()); }
    drop(conn);

    read_vault_note(std::path::Path::new(&base), &note_path)
}

fn read_vault_note(base: &std::path::Path, note_path: &str) -> Result<String, String> {
    use std::{fs, io::Read};

    // Stored/synced paths must obey the same rules on both platforms. A
    // colon can denote a drive or alternate stream; backslashes can root or
    // escape the path on Windows even when it was stored on another OS.
    let relative = note_path.replace('\\', "/");
    if relative.is_empty() || relative.starts_with('/') || relative.contains(':') ||
        relative.split('/').any(|part| part == "..") {
        return Err("Expected a relative Obsidian note path".into());
    }
    let read_error = |e| format!("Cannot read note: {e}");
    let base = base.canonicalize().map_err(read_error)?;
    let path = base.join(relative).canonicalize().map_err(read_error)?;
    if !path.starts_with(&base) || !path.metadata().map_err(read_error)?.is_file() {
        return Err("Expected a regular note file inside the configured Obsidian vaults".into());
    }

    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let mut file = options.open(path).map_err(read_error)?;
    let metadata = file.metadata().map_err(read_error)?;
    if !metadata.is_file() || !single_note_link(&file, &metadata).map_err(read_error)? {
        return Err("The Obsidian note is not a regular file with one link".into());
    }
    let mut content = String::new();
    file.read_to_string(&mut content).map_err(read_error)?;
    Ok(content)
}

#[cfg(unix)]
fn single_note_link(_: &std::fs::File, metadata: &std::fs::Metadata) -> std::io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    Ok(metadata.nlink() == 1)
}

#[cfg(windows)]
fn single_note_link(file: &std::fs::File, _: &std::fs::Metadata) -> std::io::Result<bool> {
    use std::{mem::MaybeUninit, os::windows::io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle};
    let mut info = MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    // SAFETY: the live file handle and out pointer are valid; the structure
    // is initialized by Windows only when the call succeeds.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle().cast(), info.as_mut_ptr()) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(unsafe { info.assume_init() }.nNumberOfLinks == 1)
}

#[cfg(test)]
mod vault_read_tests {
    use super::read_vault_note;
    use std::{fs, path::PathBuf};

    fn fixture() -> (tempfile::TempDir, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().join("vaults");
        let folder = base.join("Vault/Folder");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("Заметка 📝.md"), "owner note").unwrap();
        fs::create_dir(root.path().join("vaults-other")).unwrap();
        fs::write(root.path().join("vaults-other/fixture.md"), "synthetic sibling").unwrap();
        (root, base)
    }

    #[test]
    fn obsidian_vault_read_requires_portable_relative_paths() {
        let (root, base) = fixture();
        assert_eq!(read_vault_note(&base, "Vault/Folder/Заметка 📝.md").unwrap(), "owner note");
        assert_eq!(read_vault_note(&base, r"Vault\Folder\Заметка 📝.md").unwrap(), "owner note");
        let sibling = root.path().join("vaults-other/fixture.md");
        for path in [sibling.to_str().unwrap(), "../vaults-other/fixture.md", "Vault/../Vault/Folder/Заметка 📝.md"] {
            assert!(read_vault_note(&base, path).is_err(), "non-relative or parent path was accepted");
        }
        #[cfg(not(windows))]
        {
            // These are legal Unix filenames, not portable vault-relative paths.
            for path in ["C:drive.md", "C:/drive.md", "\\\\server\\share\\note.md", "Vault/Folder/Note.md:stream"] {
                let full = base.join(path);
                fs::create_dir_all(full.parent().unwrap()).unwrap();
                fs::write(full, "synthetic note").unwrap();
                assert!(read_vault_note(&base, path).is_err(), "nonportable path was accepted: {path}");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn obsidian_vault_read_rejects_symlink_to_sibling_tree() {
        let (root, base) = fixture();
        let linked = base.join("Vault/linked");
        std::os::unix::fs::symlink(root.path().join("vaults-other"), &linked).unwrap();
        assert!(read_vault_note(&base, "Vault/linked/fixture.md").is_err());
        let inner = base.join("Vault/Folder/Заметка 📝.md");
        std::os::unix::fs::symlink(inner, base.join("Vault/inside.md")).unwrap();
        assert_eq!(read_vault_note(&base, "Vault/inside.md").unwrap(), "owner note");
    }

    #[test]
    fn obsidian_vault_read_rejects_ambiguous_hard_link() {
        let (root, base) = fixture();
        fs::hard_link(root.path().join("vaults-other/fixture.md"), base.join("Vault/alias.md")).unwrap();
        assert!(read_vault_note(&base, "Vault/alias.md").is_err());
    }
}

/// Link an existing note to a snippet (set obsidian_note field)
#[tauri::command]
pub fn link_obsidian_note(state: State<DbState>, snippet_id: i64, note_path: String, expected_revision:Option<String>) -> Result<ui::Commit, AgentError> {
    let mut conn = state.lock_recover();
    ui::commit(&mut conn,RecordKind::Snippet,snippet_id,expected_revision,|tx|queries::update_shortcut_obsidian_note(tx,snippet_id,&note_path))
}
