//! Single-use local database for the isolated portable Windows QA executable.
use super::{private_fs, runtime::Runtime};
use crate::db::{queries, run_migrations, DbState};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::Serialize;
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
};
use uuid::Uuid;

const DB_NAME: &str = "qa.sqlite3";
const STORAGE_ERROR: &str = "Could not initialize the QA database";
const SNAPSHOT_ERROR: &str = "Could not read the QA snapshot";

pub(crate) struct Session {
    pub(crate) db: DbState,
    root: PathBuf,
    identifier: String,
    marker: String,
    fixtures: [String; 4],
    // Keep the database, WebView directory, and every enclosing name pinned
    // on Windows until the app stops the runtime and drops the Session.
    _database: fs::File,
    webview_dir: PathBuf,
    _webview_directory: fs::File,
    _directory: fs::File,
    _parent_guards: Vec<fs::File>,
}

#[derive(Serialize)]
pub(crate) struct Snapshot {
    marker: String,
    samples: Vec<Sample>,
}

#[derive(Serialize)]
struct Sample {
    kind: &'static str,
    title: String,
    text: String,
    truncated: bool,
}

impl Session {
    #[cfg(windows)]
    pub(crate) fn new() -> Result<Self, &'static str> {
        // dirs' Windows implementation uses the OS LocalAppData known folder.
        // No CLI, application config or environment fallback for the profile.
        let parent = dirs::data_local_dir().ok_or("Windows LocalAppData is unavailable")?;
        Self::create(&parent, Uuid::new_v4())
    }

    #[cfg(test)]
    fn new_for_test(parent: &Path, id: Uuid) -> Result<Self, &'static str> {
        Self::create(parent, id)
    }

    fn create(parent: &Path, id: Uuid) -> Result<Self, &'static str> {
        let host = hostname::get().ok().filter(|name| !name.is_empty())
            .ok_or("Could not identify the computer for local QA settings")?;
        let (parent, parent_guards) = private_fs::pin_qa_parent(parent)
            .map_err(|_| "QA profile parent is not a safe local directory")?;
        let identifier = format!("com.keyboard-helper.qa.{id}");
        let root = parent.join(&identifier);
        let directory = private_fs::create_qa_directory(&root)
            .map_err(|_| "Could not create a fresh QA profile")?;
        let (webview_dir, webview_directory) = reserve_webview_directory(&root)?;
        let (mut conn, database) = open_database(&root)?;
        run_migrations(&conn).map_err(|_| STORAGE_ERROR)?;
        let fixtures = seed(&mut conn, &host.to_string_lossy()).map_err(|_| STORAGE_ERROR)?;
        Ok(Self {
            db: DbState::new(conn),
            root,
            identifier,
            marker: id.simple().to_string(),
            fixtures,
            _database: database,
            webview_dir,
            _webview_directory: webview_directory,
            _directory: directory,
            _parent_guards: parent_guards,
        })
    }

    pub(crate) fn ipc_dir(&self) -> PathBuf {
        self.root().join("agent-ipc")
    }

    pub(crate) fn webview_dir(&self) -> &Path {
        &self.webview_dir
    }

    pub(crate) fn identifier(&self) -> &str {
        &self.identifier
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn runtime(&self) -> Runtime {
        let runtime = Runtime::new(Arc::new(self.db.clone()), Some(self.ipc_dir()));
        // The dashboard refreshes from the committed DB on demand. No sync
        // dispatcher or production events are installed in the QA process.
        runtime.set_commit_hook(Arc::new(|_| {}));
        runtime
    }

    pub(crate) fn snapshot(&self) -> Result<Snapshot, &'static str> {
        const NOTE: &str = "SELECT title,content FROM notes WHERE uuid=?1 AND sync_status!='deleted'";
        const SNIPPET: &str =
            "SELECT name,value FROM shortcuts WHERE uuid=?1 AND sync_status!='deleted'";
        const TASK: &str = "SELECT title,notes_md FROM tasks WHERE uuid=?1 AND sync_status!='deleted'";
        let conn = self.db.lock_recover();
        let mut samples = Vec::with_capacity(self.fixtures.len());
        for (uuid, (kind, sql)) in self.fixtures.iter().zip([
            ("note", NOTE),
            ("note", NOTE),
            ("snippet", SNIPPET),
            ("task", TASK),
        ]) {
            let sample = conn
                .query_row(sql, [uuid], |row| {
                    let (title, title_cut) = limit(&row.get::<_, String>(0)?, 100);
                    let (text, text_cut) = limit(&row.get::<_, String>(1)?, 300);
                    Ok(Sample { kind, title, text, truncated: title_cut || text_cut })
                })
                .optional()
                .map_err(|_| SNAPSHOT_ERROR)?;
            samples.extend(sample);
        }
        Ok(Snapshot { marker: self.marker.clone(), samples })
    }
}

fn reserve_webview_directory(root: &Path) -> Result<(PathBuf, fs::File), &'static str> {
    let path = root.join("webview");
    let directory = private_fs::create_qa_directory(&path)
        .map_err(|_| "Could not create a fresh QA WebView directory")?;
    Ok((path, directory))
}

fn assert_no_sidecars(root: &Path) -> Result<(), &'static str> {
    for leaf in ["qa.sqlite3-wal", "qa.sqlite3-shm", "qa.sqlite3-journal"] {
        match fs::symlink_metadata(root.join(leaf)) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            _ => return Err("Unexpected QA SQLite sidecar"),
        }
    }
    Ok(())
}

fn open_database(root: &Path) -> Result<(Connection, fs::File), &'static str> {
    assert_no_sidecars(root)?;
    let path = root.join(DB_NAME);
    let reservation = private_fs::reserve_qa_database(&path)
        .map_err(|_| "Could not reserve the QA database")?;
    let identity = same_file::Handle::from_file(reservation.try_clone().map_err(|_| STORAGE_ERROR)?)
        .map_err(|_| STORAGE_ERROR)?;
    let check_identity = |path: &Path| {
        let current = private_fs::qa_database_identity(path).map_err(|_| STORAGE_ERROR)?;
        if current == identity && current.as_file().metadata().map_err(|_| STORAGE_ERROR)?.len() == 0 {
            Ok(())
        } else {
            Err(STORAGE_ERROR)
        }
    };
    check_identity(&path)?;
    assert_no_sidecars(root)?;
    let conn = Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    ).map_err(|_| STORAGE_ERROR)?;
    let sqlite_path = Path::new(conn.path().ok_or(STORAGE_ERROR)?);
    if path.canonicalize().map_err(|_| STORAGE_ERROR)?
        != sqlite_path.canonicalize().map_err(|_| STORAGE_ERROR)?
    {
        return Err(STORAGE_ERROR);
    }
    check_identity(sqlite_path)?;
    assert_no_sidecars(root)?;
    Ok((conn, reservation))
}

fn seed(conn: &mut Connection, host: &str) -> rusqlite::Result<[String; 4]> {
    let tx = conn.transaction()?;
    queries::set_setting(&tx, host, "ui_language", "ru")?;
    let parent = queries::create_note_folder(&tx, "QA · Заметки", 0, None)?;
    let parent_id = parent.id.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
    let child = queries::create_note_folder(&tx, "QA · Закрытая", 0, Some(parent_id))?;
    let child_id = child.id.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
    let visible = queries::create_note(
        &tx, parent_id, "QA · Пример заметки", "Учебная заметка для чтения и редактирования 🧪",
    )?;
    let hidden = queries::create_note(
        &tx, child_id, "QA · Закрытая заметка", "Учебная проверка: доступ к родителю не открывает дочернюю папку.",
    )?;
    let snippet = queries::create_shortcut(
        &tx, "QA · Пример сниппета", "Учебный текст без команды.", "", "[]", "",
    )?;
    let task = queries::create_task(&tx, "QA · Пример задачи", None, None)?;
    let task_id = task.id.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
    queries::update_task(
        &tx, task_id, &task.title, None, None, false, None, None,
        "Проверить синтетическую заметку и вернуть исходный текст.",
    )?;
    tx.commit()?;
    Ok([visible.uuid, hidden.uuid, snippet.uuid, task.uuid])
}

fn limit(value: &str, max_chars: usize) -> (String, bool) {
    let mut chars = value.chars();
    let prefix = chars.by_ref().take(max_chars).collect();
    (prefix, chars.next().is_some())
}

#[cfg(test)]
mod tests;
