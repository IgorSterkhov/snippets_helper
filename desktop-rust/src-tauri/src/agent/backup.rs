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

const DAILY_BACKUP_RETENTION: usize = 7;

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

/// One backup location for both the trusted UI and agent write services.
pub(super) fn ensure_profile_backup(conn: &Connection) -> Result<(), AgentError> {
    let path = conn.path().filter(|p| !p.is_empty()).ok_or_else(|| {
        AgentError::new("backup", "Enabled writes require a persistent profile")
    })?;
    let directory = Path::new(path)
        .parent()
        .ok_or_else(|| AgentError::new("backup", "Missing profile directory"))?
        .join("agent-backups");
    ensure_daily_backup(conn, &directory).map(|_| ())
}

#[cfg_attr(windows, derive(Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq))]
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

fn check_retention_window(entries: &[Registered], day: &str) -> Result<(), AgentError> {
    // The registry is ordered newest first, just as when choosing what to expire.
    // A previous interruption may have left an expired day registered on disk.
    if entries
        .get(DAILY_BACKUP_RETENTION - 1)
        .is_some_and(|entry| day < entry.day.as_str())
    {
        return Err(error(
            "Requested day is outside backup retention; check the system date",
        ));
    }
    Ok(())
}

fn open_backup(path: &Path) -> std::io::Result<same_file::Handle> {
    #[cfg(windows)]
    {
        private_fs::open_backup_file(path, 1)
    }
    #[cfg(unix)]
    {
        private_fs::regular_file(path)?;
        same_file::Handle::from_path(path)
    }
}

fn hash_open(mut file: &fs::File) -> Result<(u64, String), AgentError> {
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

fn verified_backup(
    entry: &Registered,
    directory: &Path,
    profile: &str,
) -> Result<(PathBuf, same_file::Handle), AgentError> {
    let path = registered_path(entry, directory, profile)?;
    let file = open_backup(&path).map_err(error)?;
    verify_backup_contents(entry, &file)?;
    Ok((path, file))
}

fn verify_backup_contents(entry: &Registered, file: &same_file::Handle) -> Result<(), AgentError> {
    let (size, hash) = hash_open(file.as_file())?;
    if size != entry.size || hash != entry.hash {
        return Err(error("Registered backup contents changed"));
    }
    Ok(())
}

// After an interruption following COMMIT, the registry proves which final
// file the staging name belongs to. Never infer ownership from its name alone.
fn reconcile_committed_stage(
    conn: &Connection,
    dir: &Path,
    profile: &str,
    stage: &Path,
    day: &str,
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
    #[cfg(unix)]
    let meta = fs::symlink_metadata(stage).map_err(error)?;
    #[cfg(unix)]
    if !meta.is_file() {
        return Err(error("Unexpected backup staging file type"));
    }
    #[cfg(unix)]
    let handle = same_file::Handle::from_path(stage).map_err(error)?;
    #[cfg(windows)]
    let handle = private_fs::open_backup_file(stage, 2).map_err(error)?;
    let entries = registered(&tx)?;
    check_retention_window(&entries, day)?;
    for entry in entries {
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
        #[cfg(unix)]
        let final_file = fs::File::open(&final_path).map_err(error)?;
        #[cfg(windows)]
        let final_file = private_fs::open_backup_file(&final_path, 2).map_err(error)?;
        #[cfg(windows)]
        if final_file != handle {
            return Err(error("Registered backup identity changed"));
        }
        #[cfg(unix)]
        let (size, hash) = hash_open(&final_file)?;
        #[cfg(windows)]
        let (size, hash) = hash_open(final_file.as_file())?;
        if size != entry.size || hash != entry.hash {
            return Err(error("Registered backup contents changed"));
        }
        #[cfg(unix)]
        {
            if same_file::Handle::from_path(stage).map_err(error)? != handle {
                return Err(error("Staging identity changed"));
            }
            fs::remove_file(stage).map_err(error)?;
        }
        #[cfg(windows)]
        private_fs::delete_backup_file(stage, &handle, 2).map_err(error)?;
        tx.commit()?;
        return Ok(());
    }
    #[cfg(unix)]
    {
        tx.commit()?;
        Ok(())
    }
    #[cfg(windows)]
    Err(error("Unregistered backup staging link"))
}

// Keep a handle to the exclusive reservation, not just a filename. Never
// remove a replacement, symlink, or an older attempt discovered on disk.
struct Attempt {
    file: same_file::Handle,
    #[cfg(windows)]
    reservation: Option<fs::File>,
    staging: PathBuf,
    published: Option<PathBuf>,
}
impl Attempt {
    fn remove_own(&self, path: &Path, _links: u32) -> std::io::Result<()> {
        #[cfg(windows)]
        {
            private_fs::delete_backup_file(path, &self.file, _links)
        }
        #[cfg(unix)]
        {
            private_fs::no_links(path)?;
            if same_file::Handle::from_path(path)? != self.file {
                return Err(std::io::Error::other("Backup file identity changed"));
            }
            fs::remove_file(path)
        }
    }
}
impl Drop for Attempt {
    fn drop(&mut self) {
        #[cfg(windows)]
        drop(self.reservation.take());
        if let Some(path) = self.published.as_deref() {
            let _ = self.remove_own(path, 2);
        }
        let _ = self.remove_own(&self.staging, 1);
    }
}

fn ensure_for_day(conn: &Connection, directory: &Path, day: &str) -> Result<PathBuf, AgentError> {
    if !conn.is_autocommit() {
        return Err(error("Source transaction must be closed before backup"));
    }
    chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d").map_err(error)?;
    let _directory = private_fs::open_private_directory(directory).map_err(error)?;
    let profile: String = conn.query_row(
        "SELECT profile_uuid FROM agent_local_profile WHERE singleton=1",
        [],
        |r| r.get(0),
    )?;
    uuid::Uuid::parse_str(&profile).map_err(error)?;
    let temporary = directory.join(format!("backup-{profile}.pending.tmp"));
    reconcile_committed_stage(conn, directory, &profile, &temporary, day)?;
    let entries = registered(conn)?;
    check_retention_window(&entries, day)?;
    if let Some(entry) = entries.iter().find(|e| e.day == day) {
        let (path, _) = verified_backup(entry, directory, &profile)?;
        #[cfg(windows)]
        rotate_windows(conn, directory, &profile)?;
        return Ok(path);
    }
    // Finish old interrupted expiration before registering a later day.
    // Rotation re-verifies the seven retained copies before unlink.
    #[cfg(windows)]
    rotate_windows(conn, directory, &profile)?;

    let name = format!("backup-{profile}-{day}-{}.sqlite3", uuid::Uuid::new_v4());
    // A crash can leave at most this one in-progress slot per profile. If
    // its identity can no longer be proven, preserve it for explicit repair.
    let final_path = directory.join(&name);
    #[cfg(unix)]
    let reservation = {
        use std::os::unix::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)
    };
    #[cfg(windows)]
    let reservation = private_fs::create_backup_file(&temporary);
    let reservation =
        reservation.map_err(|e| error(format!("Cannot reserve {}: {e}", temporary.display())))?;
    #[cfg(unix)]
    let file = same_file::Handle::from_file(reservation).map_err(error)?;
    #[cfg(windows)]
    let file = {
        let file = open_backup(&temporary).map_err(error)?;
        if private_fs::backup_file_identity(file.as_file()).map_err(error)?
            != private_fs::backup_file_identity(&reservation).map_err(error)?
        {
            return Err(error("Backup staging identity changed"));
        }
        file
    };
    let mut attempt = Attempt {
        file,
        #[cfg(windows)]
        reservation: Some(reservation),
        staging: temporary.clone(),
        published: None,
    };
    if open_backup(&temporary).map_err(error)? != attempt.file {
        return Err(error("Backup staging identity changed"));
    }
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
    let checked = open_backup(&temporary).map_err(error)?;
    if checked != attempt.file {
        return Err(error("Backup staging identity changed"));
    }
    #[cfg(unix)]
    attempt.file.as_file().sync_all().map_err(error)?;
    #[cfg(windows)]
    attempt
        .reservation
        .as_ref()
        .ok_or_else(|| error("Missing backup reservation"))?
        .sync_all()
        .map_err(error)?;
    let (size, hash) = hash_open(checked.as_file())?;
    // Keep rename/delete blocked through SQLite close, flush and hash. The
    // verified read handle remains available for publication identity checks.
    #[cfg(windows)]
    drop(attempt.reservation.take());
    // Register before publication in a transaction: a registration failure
    // leaves no final file. Keep staging until commit so a crash cannot
    // silently open a stream of new attempts on subsequent writes.
    let tx = conn.unchecked_transaction()?;
    tx.execute("INSERT INTO agent_backups(day,profile_uuid,directory,filename,sha256,size_bytes) VALUES(?1,?2,?3,?4,?5,?6)",params![day,profile,directory.to_str().ok_or_else(||error("Non-UTF-8 backup path"))?,name,hash,size])?;
    if open_backup(&temporary).map_err(error)? != attempt.file {
        return Err(error("Backup staging identity changed"));
    }
    fs::hard_link(&temporary, &final_path).map_err(error)?;
    attempt.published = Some(final_path.clone());
    #[cfg(unix)]
    let final_handle = same_file::Handle::from_path(&final_path).map_err(error)?;
    #[cfg(windows)]
    let final_handle = private_fs::open_backup_file(&final_path, 2).map_err(error)?;
    if final_handle != attempt.file {
        return Err(error("Backup publication identity changed"));
    }
    drop(final_handle);
    tx.commit()?;
    attempt.published = None;
    let cleanup =
        rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    // A concurrent recovery may already have detached this exact stage.
    #[cfg(unix)]
    if same_file::Handle::from_path(&temporary).ok().as_ref() == Some(&attempt.file) {
        attempt.remove_own(&temporary, 2).map_err(error)?;
    }
    #[cfg(windows)]
    match private_fs::delete_backup_file(&temporary, &attempt.file, 2) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(error(e)),
    }
    cleanup.commit()?;
    drop(attempt);
    open_backup(&final_path).map_err(error)?;

    #[cfg(unix)]
    rotate_verified(conn, directory, &profile, &registered(conn)?)?;
    #[cfg(windows)]
    rotate_windows(conn, directory, &profile)?;
    Ok(final_path)
}

#[cfg(unix)]
fn rotate_verified(
    conn: &Connection,
    directory: &Path,
    profile: &str,
    entries: &[Registered],
) -> Result<(), AgentError> {
    // Validate the entire deletion set before removing even its first entry.
    for entry in entries.iter().skip(DAILY_BACKUP_RETENTION) {
        verified_backup(entry, directory, profile)?;
    }
    for entry in entries.iter().skip(DAILY_BACKUP_RETENTION) {
        let (path, _file) = verified_backup(entry, directory, profile)?;
        fs::remove_file(path).map_err(error)?;
        conn.execute(
            "DELETE FROM agent_backups WHERE day=?1 AND filename=?2",
            params![entry.day, entry.filename],
        )?;
    }
    Ok(())
}

#[cfg(windows)]
#[derive(serde::Serialize, serde::Deserialize)]
struct Expiration {
    entry: Registered,
    file_id: [u32; 3],
}

#[cfg(windows)]
fn pending_expiration(conn: &Connection) -> Result<Option<Expiration>, AgentError> {
    use rusqlite::OptionalExtension;
    let exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='agent_backup_expiration')",
        [],
        |r| r.get(0),
    )?;
    if !exists {
        return Ok(None);
    }
    let payload: Option<String> = conn
        .query_row(
            "SELECT payload FROM agent_backup_expiration WHERE singleton=1",
            [],
            |r| r.get(0),
        )
        .optional()?;
    payload
        .map(|value| serde_json::from_str(&value).map_err(error))
        .transpose()
}

#[cfg(windows)]
fn rotate_windows(conn: &Connection, directory: &Path, profile: &str) -> Result<(), AgentError> {
    let count: u64 = conn.query_row("SELECT count(*) FROM agent_backups", [], |r| r.get(0))?;
    if count <= DAILY_BACKUP_RETENTION as u64 && pending_expiration(conn)?.is_none() {
        return Ok(());
    }
    // Ensure the intent commit reaches disk before unlink, even if the
    // connection normally uses WAL with synchronous=NORMAL.
    let sync: u32 = conn.pragma_query_value(None, "synchronous", |r| r.get(0))?;
    if sync < 2 {
        conn.pragma_update(None, "synchronous", "FULL")?;
    }
    let result = finish_windows_rotation(conn, directory, profile);
    if sync < 2 {
        let restored = conn.pragma_update(None, "synchronous", sync);
        result?;
        restored?;
        Ok(())
    } else {
        result
    }
}

#[cfg(windows)]
fn finish_windows_rotation(
    conn: &Connection,
    directory: &Path,
    profile: &str,
) -> Result<(), AgentError> {
    // Keep verified files pinned across the intent commit and the unlink.
    // Only reuse that check while both the registry set and guards survive.
    let mut guarded = None::<(Vec<Registered>, Vec<same_file::Handle>)>;
    loop {
        let tx =
            rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
        let entries = registered(&tx)?;
        let pending = pending_expiration(&tx)?;
        if entries.len() <= DAILY_BACKUP_RETENTION {
            return if pending.is_some() {
                Err(error("Expiration does not match an old registered backup"))
            } else {
                Ok(())
            };
        }
        let (retained, expired) = entries.split_at(DAILY_BACKUP_RETENTION);
        if guarded
            .as_ref()
            .is_none_or(|(checked, _)| checked.as_slice() != retained)
        {
            let handles = retained
                .iter()
                .map(|entry| {
                    let path = registered_path(entry, directory, profile)?;
                    let file = private_fs::pin_retained_backup(&path).map_err(error)?;
                    verify_backup_contents(entry, &file)?;
                    Ok(file)
                })
                .collect::<Result<Vec<_>, AgentError>>()?;
            guarded = Some((retained.to_vec(), handles));
        }
        if let Some(intent) = pending {
            let entry = expired
                .iter()
                .find(|entry| *entry == &intent.entry)
                .ok_or_else(|| error("Expiration does not match an old registered backup"))?;
            let path = registered_path(entry, directory, profile)?;
            match open_backup(&path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound =>
                {
                    // This exact checked name already disappeared after the
                    // committed intent. No other absent entry gets this exception.
                    if !matches!(
                        fs::symlink_metadata(&path),
                        Err(confirm) if confirm.kind() == std::io::ErrorKind::NotFound
                    ) {
                        return Err(error("Cannot verify that the expired backup is absent"));
                    }
                }
                Err(e) => return Err(error(e)),
                Ok(file) => {
                    if private_fs::backup_file_identity(file.as_file()).map_err(error)?
                        != intent.file_id
                    {
                        return Err(error("Expiring backup identity changed"));
                    }
                    verify_backup_contents(entry, &file)?;
                    private_fs::delete_backup_file(&path, &file, 1).map_err(error)?;
                }
            }
            let removed = tx.execute(
                "DELETE FROM agent_backups WHERE day=?1 AND filename=?2",
                params![entry.day, entry.filename],
            )?;
            let cleared = tx.execute("DELETE FROM agent_backup_expiration WHERE singleton=1", [])?;
            if removed != 1 || cleared != 1 {
                return Err(error("Could not complete backup expiration"));
            }
            tx.commit()?;
            continue;
        }
        // Validate the entire deletion set before recording the first
        // intent; later iterations revalidate before any additional deletion.
        let mut candidate = None;
        for entry in expired {
            let (_, file) = verified_backup(entry, directory, profile)?;
            if candidate.is_none() {
                candidate = Some(Expiration {
                    entry: entry.clone(),
                    file_id: private_fs::backup_file_identity(file.as_file()).map_err(error)?,
                });
            }
        }
        let Some(intent) = candidate else {
            return Ok(());
        };
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS agent_backup_expiration (
                 singleton INTEGER PRIMARY KEY CHECK(singleton=1), payload TEXT NOT NULL
             )",
        )?;
        let payload = serde_json::to_string(&intent).map_err(error)?;
        if tx.execute(
            "INSERT INTO agent_backup_expiration(singleton,payload) VALUES(1,?1)",
            [payload],
        )? != 1
        {
            return Err(error("Could not record backup expiration"));
        }
        tx.commit()?; // durable before the next iteration can detach the NTFS name
    }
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
    fn clock_rollback_refuses_new_day_outside_seven_retained_backups() {
        let root = tempfile::tempdir().unwrap();
        let conn = Connection::open(root.path().join("profile.db")).unwrap();
        run_migrations(&conn).unwrap();
        let dir = root.path().join("backups");
        let retained: Vec<_> = (2..=8)
            .map(|day| ensure_for_day(&conn, &dir, &format!("2026-09-{day:02}")).unwrap())
            .collect();
        let unrelated = dir.join("user.sqlite3");
        fs::write(&unrelated, "not registered").unwrap();

        if let Ok(path) = ensure_for_day(&conn, &dir, "2026-09-01") {
            panic!(
                "an out-of-window new day returned success (file still exists: {})",
                path.is_file()
            );
        }
        assert_eq!(registered(&conn).unwrap().len(), 7);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 8);
        assert!(retained.iter().all(|path| path.is_file()));
        assert_eq!(fs::read_to_string(&unrelated).unwrap(), "not registered");
        assert_eq!(
            ensure_for_day(&conn, &dir, "2026-09-02").unwrap(),
            retained[0],
            "reusing the seventh most recent backup is allowed"
        );
    }

    #[test]
    fn clock_rollback_refuses_old_registered_day_after_interrupted_rotation() {
        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("profile.db");
        let conn = Connection::open(&database).unwrap();
        run_migrations(&conn).unwrap();
        let dir = root.path().join("backups");
        let backups: Vec<_> = (1..=7)
            .map(|day| ensure_for_day(&conn, &dir, &format!("2026-09-{day:02}")).unwrap())
            .collect();
        let alias = root.path().join("temporary-fixture-link");
        // An extra link blocks verification of the expired backup after day 8 commits.
        fs::hard_link(&backups[0], &alias).unwrap();
        assert!(ensure_for_day(&conn, &dir, "2026-09-08").is_err());
        fs::remove_file(alias).unwrap();
        drop(conn);

        let reopened = Connection::open(&database).unwrap();
        let before: Vec<_> = registered(&reopened)
            .unwrap()
            .into_iter()
            .map(|entry| (entry.day, entry.filename))
            .collect();
        assert_eq!(before.len(), 8);
        assert_eq!(before[0].0, "2026-09-08");
        assert_eq!(before[7].0, "2026-09-01");
        // Model the committed staging alias left by a crash after a newer
        // backup was registered, alongside the expired registered day.
        let current = &registered(&reopened).unwrap()[0];
        let latest = dir.join(&current.filename);
        let stage = dir.join(format!("backup-{}.pending.tmp", current.profile));
        fs::hard_link(&latest, &stage).unwrap();
        if let Ok(path) = ensure_for_day(&reopened, &dir, "2026-09-01") {
            panic!(
                "an out-of-window registered day returned success (file still exists: {})",
                path.is_file()
            );
        }
        let after: Vec<_> = registered(&reopened)
            .unwrap()
            .into_iter()
            .map(|entry| (entry.day, entry.filename))
            .collect();
        assert_eq!(after, before, "refusal must not rotate the registered set");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 9);
        assert_eq!(same_file::Handle::from_path(&stage).unwrap(), same_file::Handle::from_path(&latest).unwrap());
        assert!(before.iter().all(|(_, name)| dir.join(name).is_file()));

        let corrected = ensure_for_day(&reopened, &dir, "2026-09-09").unwrap();
        assert!(corrected.is_file());
        assert!(!stage.exists());
        assert_eq!(
            ensure_for_day(&reopened, &dir, "2026-09-09").unwrap(),
            corrected
        );
        assert!(!backups[0].exists());
        assert!(!backups[1].exists());
        assert_eq!(registered(&reopened).unwrap().len(), 7);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 7);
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

    #[cfg(windows)]
    fn grant_everyone_read(path: &Path) {
        use std::{
            os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
            ptr,
        };
        use windows_sys::Win32::{
            Foundation::LocalFree,
            Security::{
                Authorization::{
                    ConvertStringSecurityDescriptorToSecurityDescriptorW, SetSecurityInfo,
                    SE_FILE_OBJECT,
                },
                GetSecurityDescriptorDacl, DACL_SECURITY_INFORMATION,
                PROTECTED_DACL_SECURITY_INFORMATION,
            },
            Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, READ_CONTROL, WRITE_DAC},
        };
        let file = fs::OpenOptions::new()
            // SetSecurityInfo also needs READ_CONTROL on the fixture handle.
            .access_mode(READ_CONTROL | WRITE_DAC)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)
            .unwrap();
        let flags = if path.is_dir() { "OICI" } else { "" };
        let sddl: Vec<_> = format!("D:P(A;{flags};FA;;;OW)(A;{flags};FA;;;SY)(A;;FR;;;WD)")
            .encode_utf16()
            .chain(Some(0))
            .collect();
        unsafe {
            let mut sd = ptr::null_mut();
            assert_ne!(
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl.as_ptr(),
                    1,
                    &mut sd,
                    ptr::null_mut(),
                ),
                0
            );
            let mut present = 0;
            let mut defaulted = 0;
            let mut dacl = ptr::null_mut();
            let ok = GetSecurityDescriptorDacl(sd, &mut present, &mut dacl, &mut defaulted);
            let status = if ok != 0 && present != 0 && !dacl.is_null() {
                SetSecurityInfo(
                    file.as_raw_handle().cast(),
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    dacl,
                    ptr::null_mut(),
                )
            } else {
                u32::MAX
            };
            LocalFree(sd);
            assert_eq!(status, 0, "could not set test DACL");
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_expiration_resumes_after_unlink_and_registry_failure() {
        use std::io::Write;
        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("profile.db");
        let conn = Connection::open(&database).unwrap();
        run_migrations(&conn).unwrap();
        let dir = root.path().join("backups");
        let expired = ensure_for_day(&conn, &dir, "2026-09-01").unwrap();
        let second = ensure_for_day(&conn, &dir, "2026-09-02").unwrap();
        for day in 3..=7 {
            ensure_for_day(&conn, &dir, &format!("2026-09-{day:02}")).unwrap();
        }
        let bytes = fs::read(&expired).unwrap();
        let replacement_path = dir.join("different-file");
        private_fs::create_backup_file(&replacement_path)
            .unwrap()
            .write_all(&bytes)
            .unwrap();
        conn.execute_batch(
            "CREATE TRIGGER blocked_expiration BEFORE DELETE ON agent_backups
             BEGIN SELECT RAISE(ABORT,'simulated expiration failure'); END;",
        )
        .unwrap();
        assert!(ensure_for_day(&conn, &dir, "2026-09-08").is_err());
        assert!(!expired.exists(), "injected failure must be after unlink");
        assert_eq!(registered(&conn).unwrap().len(), 8);
        drop(conn);

        let reopened = Connection::open(&database).unwrap();
        assert!(ensure_for_day(&reopened, &dir, "2026-09-09").is_err());
        assert_eq!(
            registered(&reopened).unwrap().len(),
            8,
            "a pending expiration must block new-day publication until it can finish"
        );
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 8); // seven backups + replacement fixture
        reopened
            .execute_batch("DROP TRIGGER blocked_expiration")
            .unwrap();
        fs::rename(&replacement_path, &expired).unwrap();
        assert!(ensure_for_day(&reopened, &dir, "2026-09-08").is_err());
        assert_eq!(fs::read(&expired).unwrap(), bytes);
        assert_eq!(registered(&reopened).unwrap().len(), 8);
        fs::remove_file(expired).unwrap();
        let latest = ensure_for_day(&reopened, &dir, "2026-09-08").unwrap();
        assert!(latest.is_file());
        assert_eq!(registered(&reopened).unwrap().len(), 7);
        assert!(ensure_for_day(&reopened, &dir, "2026-09-09").unwrap().is_file());
        assert!(!second.exists());
        assert_eq!(registered(&reopened).unwrap().len(), 7);
    }

    #[cfg(windows)]
    #[test]
    fn windows_expiration_preserves_old_backup_if_newer_backup_is_invalid_without_intent() {
        for remove_newer in [false, true] {
            windows_expiration_needs_valid_newer_backup(false, remove_newer, false);
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_expiration_preserves_old_backup_if_newer_backup_is_invalid_with_intent() {
        for remove_newer in [false, true] {
            windows_expiration_needs_valid_newer_backup(true, remove_newer, false);
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_out_of_order_expiration_requires_all_retained_backups() {
        for persist_intent in [false, true] {
            for remove_newer in [false, true] {
                windows_expiration_needs_valid_newer_backup(persist_intent, remove_newer, true);
            }
        }
    }

    #[cfg(windows)]
    fn windows_expiration_needs_valid_newer_backup(
        persist_intent: bool,
        remove_newer: bool,
        out_of_order: bool,
    ) {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("profile.db");
        let conn = Connection::open(&database).unwrap();
        run_migrations(&conn).unwrap();
        let dir = root.path().join("backups");
        let old = ensure_for_day(&conn, &dir, "2026-09-01").unwrap();
        let old_bytes = fs::read(&old).unwrap();
        let last_ordered = if out_of_order { 6 } else { 7 };
        for day in 2..=last_ordered {
            ensure_for_day(&conn, &dir, &format!("2026-09-{day:02}")).unwrap();
        }
        if out_of_order {
            ensure_for_day(&conn, &dir, "2026-09-08").unwrap();
        }
        let alias = root.path().join("temporary-fixture-link");
        let guard = if persist_intent {
            // Read/verification and durable intent can succeed, but opening
            // the expired file for DELETE fails until this guard is dropped.
            Some(
                fs::OpenOptions::new()
                    .read(true)
                    .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                    .open(&old)
                    .unwrap(),
            )
        } else {
            // Link count blocks the initial validation, before any intent.
            fs::hard_link(&old, &alias).unwrap();
            None
        };
        let last_registered = if out_of_order {
            "2026-09-07"
        } else {
            "2026-09-08"
        };
        assert!(ensure_for_day(&conn, &dir, last_registered).is_err());
        assert_eq!(pending_expiration(&conn).unwrap().is_some(), persist_intent);
        assert!(old.is_file());
        let entries = registered(&conn).unwrap();
        assert_eq!(entries.len(), 8);
        assert_eq!(entries[0].day, "2026-09-08");
        let newer = dir.join(
            &entries
                .iter()
                .find(|entry| entry.day == last_registered)
                .unwrap()
                .filename,
        );
        drop(guard);
        if !persist_intent {
            fs::remove_file(alias).unwrap();
        }
        drop(conn);
        if remove_newer {
            fs::remove_file(newer).unwrap();
        } else {
            fs::write(newer, "corrupt last-registered backup").unwrap();
        }

        let reopened = Connection::open(&database).unwrap();
        for day in ["2026-09-08", "2026-09-09"] {
            assert!(ensure_for_day(&reopened, &dir, day).is_err());
            assert_eq!(fs::read(&old).unwrap(), old_bytes, "old backup must survive");
            let entries = registered(&reopened).unwrap();
            assert_eq!(entries.len(), 8, "retry must not publish another backup");
            assert_eq!(entries[7].day, "2026-09-01", "old registry row must survive");
            assert_eq!(pending_expiration(&reopened).unwrap().is_some(), persist_intent);
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_expiration_will_not_skip_a_missing_backup_without_intent() {
        let root = tempfile::tempdir().unwrap();
        let conn = crate::db::init_test_db();
        let dir = root.path().join("backups");
        let expired = ensure_for_day(&conn, &dir, "2026-09-01").unwrap();
        for day in 2..=7 {
            ensure_for_day(&conn, &dir, &format!("2026-09-{day:02}")).unwrap();
        }
        fs::remove_file(expired).unwrap();
        assert!(ensure_for_day(&conn, &dir, "2026-09-08").is_err());
        let count = registered(&conn).unwrap().len();
        assert!(ensure_for_day(&conn, &dir, "2026-09-09").is_err());
        let entries = registered(&conn).unwrap();
        assert_eq!(entries.len(), count);
        assert!(entries.iter().any(|entry| entry.day == "2026-09-01"));
    }

    #[cfg(windows)]
    #[test]
    fn windows_directory_with_everyone_read_is_rejected_without_repair() {
        let root = tempfile::tempdir().unwrap();
        let conn = crate::db::init_test_db();
        let dir = root.path().join("backups");
        let backup = ensure_for_day(&conn, &dir, "2026-09-01").unwrap();
        let bytes = fs::read(&backup).unwrap();
        grant_everyone_read(&dir);
        for day in ["2026-09-01", "2026-09-02"] {
            assert!(ensure_for_day(&conn, &dir, day).is_err());
            assert_eq!(fs::read(&backup).unwrap(), bytes);
            assert_eq!(registered(&conn).unwrap().len(), 1);
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_registered_file_with_everyone_read_is_not_reused_or_rotated() {
        let root = tempfile::tempdir().unwrap();
        let conn = crate::db::init_test_db();
        let dir = root.path().join("backups");
        let backup = ensure_for_day(&conn, &dir, "2026-09-01").unwrap();
        let bytes = fs::read(&backup).unwrap();
        grant_everyone_read(&backup);
        assert!(ensure_for_day(&conn, &dir, "2026-09-01").is_err());
        for day in 2..=7 {
            ensure_for_day(&conn, &dir, &format!("2026-09-{day:02}")).unwrap();
        }
        assert!(ensure_for_day(&conn, &dir, "2026-09-08").is_err());
        assert!(ensure_for_day(&conn, &dir, "2026-09-08").is_err());
        assert_eq!(fs::read(&backup).unwrap(), bytes);
    }

    #[cfg(windows)]
    #[test]
    fn windows_registered_file_with_extra_link_is_not_reused_or_rotated() {
        let root = tempfile::tempdir().unwrap();
        let conn = crate::db::init_test_db();
        let dir = root.path().join("backups");
        let backup = ensure_for_day(&conn, &dir, "2026-09-01").unwrap();
        let bytes = fs::read(&backup).unwrap();
        let alias = root.path().join("extra-name");
        fs::hard_link(&backup, &alias).unwrap();
        assert!(ensure_for_day(&conn, &dir, "2026-09-01").is_err());
        for day in 2..=7 {
            ensure_for_day(&conn, &dir, &format!("2026-09-{day:02}")).unwrap();
        }
        assert!(ensure_for_day(&conn, &dir, "2026-09-08").is_err());
        assert!(ensure_for_day(&conn, &dir, "2026-09-08").is_err());
        assert_eq!(fs::read(&backup).unwrap(), bytes);
        assert_eq!(fs::read(&alias).unwrap(), bytes);
    }

    #[cfg(windows)]
    fn windows_committed_pair() -> (tempfile::TempDir, Connection, PathBuf, PathBuf, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let conn = crate::db::init_test_db();
        let dir = root.path().join("backups");
        let backup = ensure_for_day(&conn, &dir, "2026-09-01").unwrap();
        let entry = registered(&conn).unwrap().pop().unwrap();
        let stage = dir.join(format!("backup-{}.pending.tmp", entry.profile));
        fs::hard_link(&backup, &stage).unwrap();
        (root, conn, dir, backup, stage)
    }

    #[cfg(windows)]
    #[test]
    fn windows_committed_pair_with_everyone_read_is_not_detached() {
        let (_root, conn, dir, backup, stage) = windows_committed_pair();
        let bytes = fs::read(&backup).unwrap();
        grant_everyone_read(&stage);
        assert!(ensure_for_day(&conn, &dir, "2026-09-01").is_err());
        assert_eq!(fs::read(&backup).unwrap(), bytes);
        assert_eq!(fs::read(&stage).unwrap(), bytes);
    }

    #[cfg(windows)]
    #[test]
    fn windows_committed_pair_with_third_link_is_not_detached() {
        let (root, conn, dir, backup, stage) = windows_committed_pair();
        let bytes = fs::read(&backup).unwrap();
        let third = root.path().join("third-name");
        fs::hard_link(&backup, &third).unwrap();
        assert!(ensure_for_day(&conn, &dir, "2026-09-01").is_err());
        for path in [backup, stage, third] {
            assert_eq!(fs::read(&path).unwrap(), bytes);
        }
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
