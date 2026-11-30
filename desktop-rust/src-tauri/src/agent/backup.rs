//! Verified, local-only daily SQLite recovery backups.
use super::private_fs;
use super::AgentError;
use rusqlite::{
    backup::{Backup, StepResult},
    params, Connection, OpenFlags,
};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::{
    fs,
    io::Read,
    time::{Duration, Instant},
};

fn error(detail: impl std::fmt::Display) -> AgentError {
    AgentError::new("backup", &format!("Recovery backup failed: {detail}"))
}

pub fn ensure_daily_backup(conn: &Connection, directory: &Path) -> Result<PathBuf, AgentError> {
    ensure_for_day(
        conn,
        directory,
        &chrono::Utc::now().format("%Y-%m-%d").to_string(),
    )
}

struct Registered {
    day: String,
    profile: String,
    directory: String,
    filename: String,
    hash: String,
    size: u64,
}

fn registered(conn: &Connection) -> Result<Vec<Registered>, AgentError> {
    let mut stmt=conn.prepare("SELECT day,profile_uuid,directory,filename,sha256,size_bytes FROM agent_backups ORDER BY day DESC")?;
    let entries = stmt
        .query_map([], |r| {
            Ok(Registered {
                day: r.get(0)?,
                profile: r.get(1)?,
                directory: r.get(2)?,
                filename: r.get(3)?,
                hash: r.get(4)?,
                size: r.get(5)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(entries)
}

fn hash_file(path: &Path) -> Result<(u64, String), AgentError> {
    private_fs::regular_file(path).map_err(error)?;
    hash_open(fs::File::open(path).map_err(error)?)
}

fn hash_open(mut file: fs::File) -> Result<(u64, String), AgentError> {
    let meta = file.metadata().map_err(error)?;
    let mut hash = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buffer).map_err(error)?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
    }
    Ok((meta.len(), hex::encode(hash.finalize())))
}

fn registered_path(
    entry: &Registered,
    directory: &Path,
    profile: &str,
) -> Result<PathBuf, AgentError> {
    let prefix = format!("backup-{profile}-{}-", entry.day);
    if entry.profile != profile
        || Path::new(&entry.directory) != directory
        || !entry.filename.starts_with(&prefix)
        || !entry.filename.ends_with(".sqlite3")
        || Path::new(&entry.filename).components().count() != 1
    {
        return Err(error("Unexpected registered backup identity/path"));
    }
    let suffix = entry
        .filename
        .strip_prefix(&prefix)
        .unwrap()
        .strip_suffix(".sqlite3")
        .unwrap();
    uuid::Uuid::parse_str(suffix).map_err(error)?;
    chrono::NaiveDate::parse_from_str(&entry.day, "%Y-%m-%d").map_err(error)?;
    Ok(directory.join(&entry.filename))
}

fn verified_path(
    entry: &Registered,
    directory: &Path,
    profile: &str,
) -> Result<PathBuf, AgentError> {
    let path = registered_path(entry, directory, profile)?;
    let (size, hash) = hash_file(&path)?;
    if size != entry.size || hash != entry.hash {
        return Err(error("Registered backup contents changed"));
    }
    Ok(path)
}

// After an interruption following COMMIT, the registry proves which final
// file the staging name belongs to. Never infer ownership from its name alone.
fn reconcile_committed_stage(
    conn: &Connection,
    dir: &Path,
    profile: &str,
    stage: &Path,
) -> Result<(), AgentError> {
    match fs::symlink_metadata(stage) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(error(e)),
        Ok(_) => {}
    }
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    match private_fs::no_links(stage) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        other => other.map_err(error)?,
    }
    let meta = fs::symlink_metadata(stage).map_err(error)?;
    if !meta.is_file() {
        return Err(error("Unexpected backup staging file type"));
    }
    let handle = same_file::Handle::from_path(stage).map_err(error)?;
    for entry in registered(&tx)? {
        // Only this profile's registry rows in this private directory can
        // identify a recoverable pair. Ignore absent or unrelated entries.
        if entry.profile != profile || Path::new(&entry.directory) != dir {
            continue;
        }
        let final_path = registered_path(&entry, dir, profile)?;
        if private_fs::no_links(&final_path).is_err()
            || same_file::Handle::from_path(&final_path).map_err(error)? != handle
        {
            continue;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.nlink() != 2
                || meta.uid() != unsafe { libc::geteuid() }
                || meta.mode() & 0o077 != 0
            {
                return Err(error("Unsafe staging link permissions/count"));
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::Storage::FileSystem::{
                GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
            };
            let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
            if unsafe {
                GetFileInformationByHandle(handle.as_file().as_raw_handle().cast(), &mut info)
            } == 0
                || info.nNumberOfLinks != 2
            {
                return Err(error("Unsafe staging link count"));
            }
        }
        let (size, hash) = hash_open(fs::File::open(&final_path).map_err(error)?)?;
        if size != entry.size || hash != entry.hash {
            return Err(error("Registered backup contents changed"));
        }
        if same_file::Handle::from_path(stage).map_err(error)? != handle {
            return Err(error("Staging identity changed"));
        }
        fs::remove_file(stage).map_err(error)?;
        break;
    }
    tx.commit()?;
    Ok(())
}

// Keep a handle to the exclusive reservation, not just a filename. Never
// remove a replacement, symlink, or an older attempt discovered on disk.
struct Attempt {
    file: same_file::Handle,
    staging: PathBuf,
    published: Option<PathBuf>,
}
impl Attempt {
    fn remove_own(&self, path: &Path) -> std::io::Result<()> {
        private_fs::no_links(path)?;
        if same_file::Handle::from_path(path)? != self.file {
            return Err(std::io::Error::other("Backup file identity changed"));
        }
        fs::remove_file(path)
    }
}
impl Drop for Attempt {
    fn drop(&mut self) {
        if let Some(path) = self.published.as_deref() {
            let _ = self.remove_own(path);
        }
        let _ = self.remove_own(&self.staging);
    }
}

fn ensure_for_day(conn: &Connection, directory: &Path, day: &str) -> Result<PathBuf, AgentError> {
    if !conn.is_autocommit() {
        return Err(error("Source transaction must be closed before backup"));
    }
    chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d").map_err(error)?;
    private_fs::private_directory(directory).map_err(error)?;
    let profile: String = conn.query_row(
        "SELECT profile_uuid FROM agent_local_profile WHERE singleton=1",
        [],
        |r| r.get(0),
    )?;
    uuid::Uuid::parse_str(&profile).map_err(error)?;
    let temporary = directory.join(format!("backup-{profile}.pending.tmp"));
    reconcile_committed_stage(conn, directory, &profile, &temporary)?;
    let entries = registered(conn)?;
    if let Some(entry) = entries.iter().find(|e| e.day == day) {
        return verified_path(entry, directory, &profile);
    }

    let name = format!("backup-{profile}-{day}-{}.sqlite3", uuid::Uuid::new_v4());
    // A crash can leave at most this one in-progress slot per profile. If
    // its identity can no longer be proven, preserve it for explicit repair.
    let final_path = directory.join(&name);
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let reservation = options
        .open(&temporary)
        .map_err(|e| error(format!("Cannot reserve {}: {e}", temporary.display())))?;
    let mut attempt = Attempt {
        file: same_file::Handle::from_file(reservation).map_err(error)?,
        staging: temporary.clone(),
        published: None,
    };
    private_fs::regular_file(&temporary).map_err(error)?;
    let mut destination = Connection::open_with_flags(
        &temporary,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(error)?;
    destination
        .busy_timeout(Duration::from_millis(250))
        .map_err(error)?;
    let start = Instant::now();
    {
        let backup = Backup::new(conn, &mut destination).map_err(error)?;
        loop {
            if start.elapsed() > Duration::from_secs(5) {
                return Err(error("Backup exceeded five-second limit"));
            }
            match backup.step(128).map_err(error)? {
                StepResult::Done => break,
                StepResult::More => {}
                _ => return Err(error("Backup source is busy; retry the write")),
            }
        }
    }
    // Materialize a self-contained file, not a destination WAL dependency.
    destination
        .execute_batch("PRAGMA journal_mode=DELETE;")
        .map_err(error)?;
    let check: String = destination
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .map_err(error)?;
    if check != "ok" {
        return Err(error("SQLite integrity check failed"));
    }
    destination.close().map_err(|(_, e)| error(e))?;
    // Windows FlushFileBuffers requires a writable handle. Never create or
    // truncate here: this is the exclusively reserved, completed output.
    private_fs::regular_file(&temporary).map_err(error)?;
    fs::OpenOptions::new()
        .write(true)
        .open(&temporary)
        .and_then(|f| f.sync_all())
        .map_err(error)?;
    let (size, hash) = hash_file(&temporary)?;
    // Register before publication in a transaction: a registration failure
    // leaves no final file. Keep staging until commit so a crash cannot
    // silently open a stream of new attempts on subsequent writes.
    let tx = conn.unchecked_transaction()?;
    tx.execute("INSERT INTO agent_backups(day,profile_uuid,directory,filename,sha256,size_bytes) VALUES(?1,?2,?3,?4,?5,?6)",params![day,profile,directory.to_str().ok_or_else(||error("Non-UTF-8 backup path"))?,name,hash,size])?;
    if same_file::Handle::from_path(&temporary).map_err(error)? != attempt.file {
        return Err(error("Backup staging identity changed"));
    }
    fs::hard_link(&temporary, &final_path).map_err(error)?;
    attempt.published = Some(final_path.clone());
    if same_file::Handle::from_path(&final_path).map_err(error)? != attempt.file {
        return Err(error("Backup publication identity changed"));
    }
    tx.commit()?;
    attempt.published = None;
    let cleanup =
        rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    // A concurrent recovery may already have detached this exact stage.
    if same_file::Handle::from_path(&temporary).ok().as_ref() == Some(&attempt.file) {
        attempt.remove_own(&temporary).map_err(error)?;
    }
    cleanup.commit()?;
    drop(attempt);
    private_fs::regular_file(&final_path).map_err(error)?;

    // Validate the entire deletion set before removing even its first entry.
    let entries = registered(conn)?;
    let old = entries
        .iter()
        .skip(7)
        .map(|e| verified_path(e, directory, &profile).map(|p| (e, p)))
        .collect::<Result<Vec<_>, _>>()?;
    for (entry, path) in old {
        verified_path(entry, directory, &profile)?;
        fs::remove_file(path).map_err(error)?;
        conn.execute(
            "DELETE FROM agent_backups WHERE day=?1 AND filename=?2",
            params![entry.day, entry.filename],
        )?;
    }
    Ok(final_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{queries, run_migrations};

    #[test]
    fn live_wal_contents_survive_backup_and_restart() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("profile.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
            .unwrap();
        run_migrations(&conn).unwrap();
        queries::create_shortcut(&conn, "WAL", "Привет 🌍", "", "[]", "").unwrap();
        assert!(root.path().join("profile.db-wal").metadata().unwrap().len() > 0);
        let directory = root.path().join("backups");
        let backup = ensure_daily_backup(&conn, &directory).unwrap();
        let restored = Connection::open(&backup).unwrap();
        assert_eq!(
            queries::list_shortcuts(&restored).unwrap()[0].value,
            "Привет 🌍"
        );
        drop(restored);
        drop(conn);
        let reopened = Connection::open(&path).unwrap();
        assert_eq!(ensure_daily_backup(&reopened, &directory).unwrap(), backup);
    }

    #[test]
    fn failed_backup_does_not_write_or_delete_unregistered_files() {
        let root = tempfile::tempdir().unwrap();
        let conn = crate::db::init_test_db();
        let directory = root.path().join("not-a-directory");
        std::fs::write(&directory, "keep me").unwrap();
        assert!(ensure_daily_backup(&conn, &directory).is_err());
        assert_eq!(std::fs::read_to_string(&directory).unwrap(), "keep me");
    }

    #[test]
    fn rotates_only_verified_registered_backups_after_new_success() {
        let root = tempfile::tempdir().unwrap();
        let conn = crate::db::init_test_db();
        let directory = root.path().join("backups");
        let first = ensure_for_day(&conn, &directory, "2026-09-01").unwrap();
        let keep = directory.join("user.sqlite3");
        std::fs::write(&keep, "not an application backup").unwrap();
        for day in 2..=8 {
            ensure_for_day(&conn, &directory, &format!("2026-09-{day:02}")).unwrap();
        }
        assert!(!first.exists());
        assert_eq!(
            std::fs::read_to_string(keep).unwrap(),
            "not an application backup"
        );
        let count: i64 = conn
            .query_row("SELECT count(*) FROM agent_backups", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 7);
    }

    #[test]
    fn tampered_registered_file_is_neither_reused_nor_deleted() {
        let root = tempfile::tempdir().unwrap();
        let conn = crate::db::init_test_db();
        let directory = root.path().join("backups");
        let backup = ensure_daily_backup(&conn, &directory).unwrap();
        std::fs::write(&backup, "replacement must survive").unwrap();
        assert!(ensure_daily_backup(&conn, &directory).is_err());
        assert_eq!(
            std::fs::read_to_string(backup).unwrap(),
            "replacement must survive"
        );
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_directories_and_registered_files() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let conn = crate::db::init_test_db();
        let directory = root.path().join("backups");
        let backup = ensure_daily_backup(&conn, &directory).unwrap();
        let alias = root.path().join("alias");
        symlink(&directory, &alias).unwrap();
        assert!(ensure_daily_backup(&conn, &alias).is_err());
        let external = root.path().join("external.sqlite3");
        std::fs::rename(&backup, &external).unwrap();
        symlink(&external, &backup).unwrap();
        assert!(ensure_daily_backup(&conn, &directory).is_err());
        assert!(external.is_file());
    }

    #[test]
    fn backup_refuses_active_source_transaction() {
        let root = tempfile::tempdir().unwrap();
        let conn = crate::db::init_test_db();
        conn.execute_batch("BEGIN IMMEDIATE").unwrap();
        let start = std::time::Instant::now();
        assert!(ensure_daily_backup(&conn, &root.path().join("backups")).is_err());
        assert!(start.elapsed() < std::time::Duration::from_secs(1));
        conn.execute_batch("ROLLBACK").unwrap();
    }

    #[test]
    fn failed_registration_never_rotates_existing_backups() {
        let root = tempfile::tempdir().unwrap();
        let conn = crate::db::init_test_db();
        let directory = root.path().join("backups");
        let mut paths = Vec::new();
        for day in 1..=7 {
            paths.push(ensure_for_day(&conn, &directory, &format!("2026-09-{day:02}")).unwrap());
        }
        conn.execute_batch("CREATE TRIGGER fail_backup_registration BEFORE INSERT ON agent_backups BEGIN SELECT RAISE(ABORT,'disk full'); END;").unwrap();
        assert!(ensure_for_day(&conn, &directory, "2026-09-08").is_err());
        assert!(paths.iter().all(|path| path.is_file()));
        let count: i64 = conn
            .query_row("SELECT count(*) FROM agent_backups", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 7);
    }

    #[test]
    fn interim_repair_failed_backup_retries_do_not_accumulate_files() {
        let root = tempfile::tempdir().unwrap();
        let conn = crate::db::init_test_db();
        let directory = root.path().join("backups");
        conn.execute_batch("CREATE TRIGGER no_register BEFORE INSERT ON agent_backups BEGIN SELECT RAISE(ABORT,'simulated failure'); END;").unwrap();
        for _ in 0..3 {
            assert!(ensure_daily_backup(&conn, &directory).is_err());
        }
        assert_eq!(
            fs::read_dir(&directory).unwrap().count(),
            0,
            "normal failed attempts must release their own file"
        );
        conn.execute_batch("DROP TRIGGER no_register").unwrap();
        assert!(ensure_daily_backup(&conn, &directory).unwrap().is_file());
    }

    #[test]
    fn interim_repair_restarts_after_registered_backup_left_its_staging_link() {
        let root = tempfile::tempdir().unwrap();
        let conn = crate::db::init_test_db();
        let dir = root.path().join("backups");
        let backup = ensure_for_day(&conn, &dir, "2026-09-01").unwrap();
        let profile: String = conn
            .query_row("SELECT profile_uuid FROM agent_local_profile", [], |r| {
                r.get(0)
            })
            .unwrap();
        let stage = dir.join(format!("backup-{profile}.pending.tmp"));
        for day in ["2026-09-01", "2026-09-02"] {
            fs::hard_link(&backup, &stage).unwrap();
            assert!(ensure_for_day(&conn, &dir, day).unwrap().is_file());
            assert!(!stage.exists());
            assert!(backup.is_file());
        }
        fs::write(&stage, "unregistered").unwrap();
        assert!(ensure_for_day(&conn, &dir, "2026-09-03").is_err());
        assert_eq!(fs::read_to_string(stage).unwrap(), "unregistered");
    }

    #[test]
    fn forged_registered_directory_never_deletes_external_file() {
        let root = tempfile::tempdir().unwrap();
        let conn = crate::db::init_test_db();
        let directory = root.path().join("backups");
        let original = ensure_for_day(&conn, &directory, "2026-09-01").unwrap();
        let external = root.path().join(original.file_name().unwrap());
        std::fs::copy(&original, &external).unwrap();
        conn.execute(
            "UPDATE agent_backups SET directory=?1",
            [root.path().to_str().unwrap()],
        )
        .unwrap();
        for day in 2..=7 {
            ensure_for_day(&conn, &directory, &format!("2026-09-{day:02}")).unwrap();
        }
        assert!(ensure_for_day(&conn, &directory, "2026-09-08").is_err());
        assert!(external.is_file());
        assert!(original.is_file());
    }
}
