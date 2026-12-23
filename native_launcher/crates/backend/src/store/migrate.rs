//! The schema of `ducky.db`: numbered SQL steps applied forward, one transaction each,
//! with `PRAGMA user_version` naming the last one applied (`backend/store/db.py::migrate`).
//! The steps are the files under `ducky_app/backend/store/migrations`, built in by
//! `build.rs`. A file written by a newer app is refused, never downgraded.
#![allow(clippy::disallowed_methods)] // runs while the store opens (off the async workers) or in the one-shot `migrate` command

use std::fs::{self, File, TryLockError};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Value};

use super::pyjson::dumps;
use super::{conn, now, Error, Result};

/// `(number, SQL)` of every step, 1..N without gaps.
pub const MIGRATIONS: &[(i64, &str)] = include!(concat!(env!("OUT_DIR"), "/migrations.rs"));

const OPEN_LOCK_NAME: &str = "ducky.db.open-lock";
/// Settings → Database → Restore puts the chosen backup here; the next open swaps it in.
pub const RESTORE_PENDING_NAME: &str = "ducky.db.restore-pending";
/// Meta row the Database tab writes into a staged backup: the snapshot it came from.
pub const RESTORE_FROM_KEY: &str = "restore_staged_from";
pub const VACUUM_PENDING_NAME: &str = "ducky.db.vacuum-pending";
pub const VACUUM_MAX_FAILURES: i64 = 3;
pub(crate) const SNAPSHOT_DIR_NAME: &str = "snapshots";
const KEEP_SNAPSHOTS: usize = 3;
/// A first open may copy a large database before it upgrades it.
pub const OPEN_LOCK_WAIT: Duration = Duration::from_secs(120);
/// Meta row: no backup could be made before this upgrade.
pub const BACKUP_FAILED_KEY: &str = "pre_migrate_backup_failed";
/// The full check reads every page and index of the file (minutes of disk on a 3 GB
/// store), so a start runs the quick check and the full one only this often.
const FULL_CHECK_EVERY_S: f64 = 7.0 * 24.0 * 3600.0;
const FULL_CHECK_KEY: &str = "last_full_integrity";
/// `{"result", "ts"}` of the last check (this one, the daily sweep, the Database tab).
const LAST_CHECK_KEY: &str = "last_integrity";
/// Left beside ducky.db by a check that failed off the open (the start-up sweep): the next
/// open checks the file under the open lock and puts the newest snapshot in its place.
pub const CHECK_FAILED_NAME: &str = "ducky.db.check-failed";
/// Meta row: which snapshot replaced a damaged file, and why.
pub const LAST_RESTORE_KEY: &str = "last_restore";

/// The schema version this build brings a database to.
pub fn head() -> i64 {
    MIGRATIONS.len() as i64
}

pub fn user_version(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row("PRAGMA user_version", [], |row| row.get(0))
}

/// The schema of the ducky.db at `path`, read without changing it; None when there is no
/// file or it can't be read. The launcher's update rollback compares it before and after a
/// start. Through SQLite, not the file header: the store's writers never auto-checkpoint, so
/// the header can lag a committed `user_version`.
pub fn schema_of(path: &Path) -> Option<i64> {
    if !path.is_file() {
        return None;
    }
    let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
    user_version(&Connection::open_with_flags(path, flags).ok()?).ok()
}

/// Apply the steps of `steps` the file does not have yet; the version it ends at.
pub fn migrate(conn: &Connection, steps: &[(i64, &str)]) -> Result<i64> {
    let from = user_version(conn)?;
    let head = steps.last().map_or(0, |step| step.0);
    if from > head {
        // The account plugin's sign-in card knows this sentence (`NEWER_DB` in its ui/account.js) and
        // offers the download instead: keep "ducky.db is at schema N but this app knows up to M".
        return Err(Error(format!(
            "ducky.db is at schema {from} but this app knows up to {head}; it was written by a newer UEFN-Ducky. \
             Update the app instead of downgrading."
        )));
    }
    if from == head {
        return Ok(from);
    }
    if from > 0 {
        // The upgrade still runs (a full disk must not keep the app from starting), but
        // never silently: stderr and a meta row the Database tab can show.
        if let Err(err) = pre_migrate_copy(conn, from) {
            eprintln!("pre-migration backup failed: {err}");
            record_backup_failure(conn, from, head, &err);
        }
    }
    for &(number, sql) in steps.iter().filter(|step| step.0 > from) {
        step(conn, number, sql)?;
    }
    Ok(head)
}

fn step(conn: &Connection, number: i64, sql: &str) -> Result<()> {
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let applied = (|| {
        // Another process opening the same file may have applied this step while this
        // one waited for the write lock; running it again would fail (ADD COLUMN).
        if user_version(conn)? < number {
            // A Windows checkout holds CRLF: the schema text SQLite keeps must not.
            conn.execute_batch(&sql.replace("\r\n", "\n"))?;
            conn.pragma_update(None, "user_version", number)?;
        }
        Ok::<(), rusqlite::Error>(())
    })();
    match applied {
        Ok(()) => Ok(conn.execute_batch("COMMIT")?),
        Err(err) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(err.into())
        }
    }
}

fn folder_of(conn: &Connection) -> Result<PathBuf> {
    let folder = conn.path().and_then(|path| Path::new(path).parent());
    folder.map(Path::to_path_buf).ok_or_else(|| Error("the database has no folder".into()))
}

/// The copies under `dir` (`ducky-*.db`), newest first.
pub(crate) fn snapshots(dir: &Path) -> Vec<(PathBuf, SystemTime)> {
    let Ok(listing) = fs::read_dir(dir) else { return Vec::new() };
    let mut found: Vec<(PathBuf, SystemTime)> = listing
        .flatten()
        .filter(|entry| entry.file_name().to_str().is_some_and(|name| name.starts_with("ducky-") && name.ends_with(".db")))
        .filter_map(|entry| Some((entry.path(), entry.metadata().ok()?.modified().ok()?)))
        .collect();
    found.sort_by_key(|copy| std::cmp::Reverse(copy.1));
    found
}

/// One copy of the database before an upgrade from schema `current`. A first open that
/// fails is retried and the next process to open the file upgrades too: a recent copy
/// for this schema, made by any of them, is the same data and is reused.
fn pre_migrate_copy(conn: &Connection, current: i64) -> Result<()> {
    let folder = folder_of(conn)?;
    let label = format!("-pre-migrate-v{current}");
    let recent = snapshots(&folder.join(SNAPSHOT_DIR_NAME)).into_iter().any(|(path, modified)| {
        let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        // A journal beside it: a copy its process never finished.
        name.contains(&label) && modified.elapsed().unwrap_or_default() < 2 * OPEN_LOCK_WAIT && !path.with_file_name(format!("{name}-journal")).exists()
    });
    if !recent {
        vacuum_into(conn, &folder, &label)?;
    }
    Ok(())
}

pub(crate) fn vacuum_into(conn: &Connection, folder: &Path, suffix: &str) -> Result<PathBuf> {
    let dir = folder.join(SNAPSHOT_DIR_NAME);
    fs::create_dir_all(&dir)?;
    // SQLite knows the PC's local time; the name is the one Python gives its copies.
    let stamp: String = conn.query_row("SELECT strftime('%Y%m%d-%H%M%S', 'now', 'localtime')", [], |row| row.get(0))?;
    let mut target = dir.join(format!("ducky-{stamp}{suffix}.db"));
    let mut n = 1;
    while target.exists() {
        n += 1;
        target = dir.join(format!("ducky-{stamp}{suffix}-{n}.db"));
    }
    conn.execute("VACUUM INTO ?1", [target.to_string_lossy().as_ref()])?;
    let all = snapshots(&dir);
    // The newest pre-upgrade copy outlives the rotation: daily copies never push it out.
    let pre_migrate = all.iter().map(|(p, _)| p.clone()).find(|p| p.file_name().is_some_and(|n| n.to_string_lossy().contains("-pre-migrate-")));
    for (old, _) in all.into_iter().skip(KEEP_SNAPSHOTS) {
        if Some(&old) != pre_migrate.as_ref() {
            let _ = fs::remove_file(old);
        }
    }
    Ok(target)
}

fn record_backup_failure(conn: &Connection, from: i64, head: i64, err: &Error) {
    let note = json!({"from": from, "to": head, "error": err.0, "ts": now()});
    let saved = conn.execute("INSERT OR REPLACE INTO meta(key, value, updated) VALUES (?1, ?2, ?3)", (BACKUP_FAILED_KEY, note.to_string(), now()));
    if let Err(err) = saved {
        eprintln!("could not record the failed pre-migration backup: {err}");
    }
}

/// Hold `ducky.db.open-lock` (an OS file lock, gone if the process dies) until the file
/// is dropped. Every process holds it while it opens ducky.db for the first time, so two
/// of them never switch to WAL, upgrade or copy the file at once.
pub fn open_lock(folder: &Path, wait: Duration) -> Result<File> {
    fs::create_dir_all(folder)?;
    let file = fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(folder.join(OPEN_LOCK_NAME))?;
    let deadline = Instant::now() + wait;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::Error(err)) => return Err(err.into()),
            Err(TryLockError::WouldBlock) if Instant::now() > deadline => {
                return Err(Error("database is locked: another UEFN Ducky process is still opening ducky.db".into()));
            }
            Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

/// A debug build must not upgrade the person's real ducky.db past the installed app's
/// schema: the installed app then refuses the file. `DUCKY_DEV_MIGRATE_REAL_DB=1` allows it.
fn refuse_dev_upgrade(path: &Path, from: i64, to: i64) -> Result<()> {
    if !cfg!(debug_assertions) || from == 0 || from >= to || std::env::var_os("DUCKY_DEV_MIGRATE_REAL_DB").is_some_and(|v| v == "1") {
        return Ok(());
    }
    let home = PathBuf::from(std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).unwrap_or_default());
    let data = if cfg!(windows) {
        home.join("AppData").join("Local")
    } else if cfg!(target_os = "macos") {
        home.join("Library").join("Application Support")
    } else {
        home.join(".local").join("share")
    };
    let same = |a: &Path, b: &Path| matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b);
    if path.parent().is_some_and(|folder| same(folder, &data.join("UEFN-Ducky"))) {
        return Err(Error(format!(
            "refusing to upgrade the real ducky.db from schema {from} to {to} from a debug build: the installed UEFN Ducky \
             could no longer open it. Point LOCALAPPDATA at a copy, or set DUCKY_DEV_MIGRATE_REAL_DB=1 to do it on purpose."
        )));
    }
    Ok(())
}

/// Bring the database at `path` to schema `to`, creating the file when it is not there.
/// The caller holds the open lock.
pub fn upgrade(path: &Path, to: i64) -> Result<i64> {
    if !(0..=head()).contains(&to) {
        return Err(Error(format!("this Ducky-Backend knows schema up to {}, not {to}", head())));
    }
    let conn = conn::open_writer(path, conn::BUSY_TIMEOUT)?;
    refuse_dev_upgrade(path, user_version(&conn)?, to)?;
    migrate(&conn, &MIGRATIONS[..to as usize])
}

/// What the backend does before it opens its store: under the open lock, bring
/// `path` to this build's schema.
pub fn ensure(path: &Path) -> Result<i64> {
    let folder = path.parent().ok_or_else(|| Error("the database has no folder".into()))?;
    let _lock = open_lock(folder, OPEN_LOCK_WAIT)?;
    // Before anything here opens ducky.db: a handle of this process would hold the file it replaces.
    let staged = apply_pending_restore(path);
    let marker = folder.join(CHECK_FAILED_NAME);
    if matches!(staged, Staged::Restored(_)) {
        // That failed check was of the file just replaced.
        let _ = fs::remove_file(&marker);
    }
    request_vacuum_if_sparse(path);
    vacuum_if_requested(path);
    let damaged = if path.is_file() && check_due(path, &marker) { damage(path)? } else { None };
    let Some(why) = damaged else {
        let _ = fs::remove_file(&marker);
        let version = upgrade(path, head())?;
        note_staged(path, staged);
        return Ok(version);
    };
    // `db.open_checked`: the newest snapshot in its place, brought to this schema and
    // checked in full.
    let restored = restore_snapshot(path)?;
    let version = upgrade(path, head())?;
    let conn = Connection::open(path)?;
    let name = restored.file_name().unwrap_or_default().to_string_lossy().into_owned();
    if conn.query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0))? != "ok" {
        return Err(Error(format!("ducky.db is corrupt and the snapshot {name} is too")));
    }
    conn.execute("INSERT OR REPLACE INTO meta(key, value, updated) VALUES (?1, ?2, ?3)", (LAST_RESTORE_KEY, format!("{name}: {why}"), now()))?;
    eprintln!("ducky.db failed its check ({why}); restored {name}");
    let _ = fs::remove_file(&marker);
    Ok(version)
}

/// Whether this open checks the file first: a check since the last start failed (its
/// marker, or a failed `last_integrity`), or the file can't even be read. Every other open
/// leaves the check to the start-up sweep, which runs it off the open: the quick check
/// reads every page (55 s on a 2.3 GB store read cold) and every read of the app waited
/// behind it, so each start showed an empty sidebar for that long.
/// ponytail: a page damaged since the last check shows as SQLITE_CORRUPT on the read that
/// meets it until the sweep's check fails and the next start restores a snapshot.
fn check_due(path: &Path, marker: &Path) -> bool {
    if marker.is_file() {
        return true;
    }
    let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let last = Connection::open_with_flags(path, flags)
        .and_then(|conn| conn.query_row("SELECT value FROM meta WHERE key=?1", [LAST_CHECK_KEY], |row| row.get::<_, String>(0)));
    match last {
        Ok(saved) => serde_json::from_str::<Value>(&saved).unwrap_or_default()["result"] != "ok",
        Err(rusqlite::Error::QueryReturnedNoRows) => false,
        Err(_) => true,
    }
}

fn busy(err: &rusqlite::Error) -> bool {
    matches!(err, rusqlite::Error::SqliteFailure(failure, _) if matches!(failure.code, rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked))
}

/// `db.startup_check`: the quick check, and the full one when the quick one fails or the
/// last full one is a week old. "ok" or the failing result.
fn startup_check(conn: &Connection) -> rusqlite::Result<String> {
    let ask = |pragma: &str| conn.query_row(pragma, [], |row| row.get::<_, String>(0));
    let quick = ask("PRAGMA quick_check")?;
    if quick == "ok" {
        let at = now();
        let _ = conn.execute("INSERT OR REPLACE INTO meta(key, value, updated) VALUES (?1, ?2, ?3)", (LAST_CHECK_KEY, json!({"result": "ok", "ts": at}).to_string(), at));
    }
    // A value that is not a number, or no meta table yet: the full check is due.
    let last = conn.query_row("SELECT CAST(value AS REAL) FROM meta WHERE key=?1", [FULL_CHECK_KEY], |row| row.get::<_, f64>(0));
    if quick == "ok" && last.is_ok_and(|at| now() - at < FULL_CHECK_EVERY_S) {
        return Ok(quick);
    }
    let full = ask("PRAGMA integrity_check")?;
    if full == "ok" {
        let at = now();
        let _ = conn.execute("INSERT OR REPLACE INTO meta(key, value, updated) VALUES (?1, ?2, ?3)", (FULL_CHECK_KEY, super::pyjson::float_repr(at), at));
    }
    Ok(full)
}

/// Why the file at `path` is damaged, or `None` when its check passes. A file another
/// process holds locked is not damage: that fails the open instead.
fn damage(path: &Path) -> Result<Option<String>> {
    let checked = (|| {
        let conn = Connection::open(path)?;
        conn.busy_timeout(conn::BUSY_TIMEOUT)?;
        startup_check(&conn)
    })();
    match checked {
        Ok(result) if result == "ok" => Ok(None),
        Ok(result) => Ok(Some(result)),
        Err(err) if busy(&err) => Err(err.into()),
        Err(err) => Ok(Some(format!("error: {err}"))),
    }
}

/// `src` renamed over `dst`, outlasting a handle open only for a moment (an antivirus).
fn replace_retrying(src: &Path, dst: &Path) -> std::io::Result<()> {
    for tried in 1..5u64 {
        match fs::rename(src, dst) {
            Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => std::thread::sleep(Duration::from_millis(50 * tried)),
            done => return done,
        }
    }
    fs::rename(src, dst)
}

/// `db.restore_snapshot`: the newest plain snapshot copied over a damaged ducky.db, whose
/// files are kept beside it as `*.corrupt`; the snapshot used. When none can be copied,
/// the files are put back as they were.
///
/// Only plain snapshots are used. A sealed one needs its account's private key and login,
/// and both live in the damaged file this replaces. One is never needed: only copies made
/// before an account's rows were sealed get sealed (`backups::seal`), the copy made right
/// after that stays plain (`seal_pending::keep_a_plain_snapshot`), and so does every daily
/// and pre-upgrade copy since. The rotation keeps the newest, so the newest are plain.
/// When only sealed ones are left (that plain copy failed and no daily one ran since), the
/// reason says so: the Database tab opens one once ducky.db is back and the account signs in.
fn restore_snapshot(path: &Path) -> Result<PathBuf> {
    let folder = path.parent().ok_or_else(|| Error("the database has no folder".into()))?;
    let found = snapshots(&folder.join(SNAPSHOT_DIR_NAME));
    if found.is_empty() {
        return Err(Error("ducky.db failed its integrity check and no snapshot exists to restore".into()));
    }
    // Never swapped under another process: its open handle would keep writing the old file.
    if held_elsewhere(path) {
        return Err(Error("ducky.db failed its integrity check while another process has it open; it is restored when nothing holds it".into()));
    }
    // The first plain snapshot that passes the full check, newest first; none: nothing is moved.
    let (sealed, plain): (Vec<PathBuf>, Vec<PathBuf>) = found.into_iter().map(|(snapshot, _)| snapshot).partition(|s| super::sealed_file::is_sealed_file(s));
    let Some(good) = plain.into_iter().find(|s| snapshot_passes(s)) else {
        if sealed.is_empty() {
            return Err(Error("ducky.db failed its integrity check and no snapshot here passes its own".into()));
        }
        return Err(Error(format!(
            "ducky.db failed its integrity check and no plain snapshot here passes its own; the snapshots left ({}) are sealed for an account, \
             and the key that opens them is in the damaged file. Nothing was moved: sign in on a working ducky.db and restore one from Settings → Database.",
            sealed.len()
        )));
    };
    let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
    // An earlier failed restore's `*.corrupt` (the person's real data) is never replaced.
    let tag = (1..).map(|n: u32| if n == 1 { String::new() } else { format!("-{n}") }).find(|tag| ["", "-wal", "-shm"].iter().all(|s| !folder.join(format!("{name}{s}.corrupt{tag}")).exists())).unwrap_or_default();
    let mut moved = Vec::new();
    for suffix in ["", "-wal", "-shm"] {
        let original = folder.join(format!("{name}{suffix}"));
        if original.exists() {
            let corrupt = folder.join(format!("{name}{suffix}.corrupt{tag}"));
            replace_retrying(&original, &corrupt)?;
            moved.push((corrupt, original));
        }
    }
    if fs::copy(&good, path).is_ok() {
        return Ok(good);
    }
    let _ = fs::remove_file(path);
    for (corrupt, original) in moved {
        let _ = fs::rename(corrupt, original);
    }
    Err(Error("ducky.db failed its integrity check and no snapshot here can be opened".into()))
}

/// What an open did with a backup the Database tab staged.
#[derive(Debug, PartialEq)]
enum Staged {
    Nothing,
    /// Another process holds ducky.db, or a move failed: still staged for a later start.
    Waiting,
    /// In place; the name the replaced file is kept under (none when there was no file).
    Restored(Option<String>),
    /// Not usable: the name it was moved aside to, and why.
    SetAside(String, String),
}

/// A local time stamp for the names of kept files (`time.strftime` in Python).
fn stamp() -> String {
    let local = Connection::open_in_memory().and_then(|conn| conn.query_row("SELECT strftime('%Y%m%d-%H%M%S', 'now', 'localtime')", [], |row| row.get(0)));
    local.unwrap_or_else(|_| format!("{:.0}", now()))
}

/// `base`, or `base-2`, `base-3`…: the first name in `folder` that neither a file nor its
/// WAL or SHM uses, so nothing kept from an earlier swap is overwritten.
fn free_name(folder: &Path, base: &str) -> PathBuf {
    let taken = |name: &str| ["", "-wal", "-shm"].iter().any(|suffix| folder.join(format!("{name}{suffix}")).exists());
    let name = (1..).map(|n: u32| if n == 1 { base.to_string() } else { format!("{base}-{n}") }).find(|name| !taken(name)).unwrap_or_else(|| base.to_string());
    folder.join(name)
}

/// `db._apply_pending_restore`: the staged backup in place of ducky.db. Never an error: an
/// open that can't swap opens the current file, so a bad backup never locks anyone out.
fn apply_pending_restore(path: &Path) -> Staged {
    let Some(folder) = path.parent() else { return Staged::Nothing };
    let pending = folder.join(RESTORE_PENDING_NAME);
    if !pending.is_file() {
        return Staged::Nothing;
    }
    let unusable = if !snapshot_passes(&pending) {
        Some("it fails its integrity check".to_string())
    } else {
        schema_of(&pending).filter(|&version| version > head()).map(|version| format!("it is at schema {version}, newer than this app's {}", head()))
    };
    if let Some(why) = unusable {
        let aside = free_name(folder, &format!("ducky.db.restore-failed-{}", stamp()));
        if let Err(err) = replace_retrying(&pending, &aside) {
            eprintln!("the staged ducky.db backup is unusable ({why}) and could not be moved aside: {err}");
            return Staged::Waiting;
        }
        eprintln!("the staged ducky.db backup is unusable ({why}); kept as {}", aside.display());
        return Staged::SetAside(aside.file_name().unwrap_or_default().to_string_lossy().into_owned(), why);
    }
    // Never swapped under another process: its open handle would keep writing the old file.
    if held_elsewhere(path) {
        eprintln!("a staged ducky.db restore waits for a start with no other process holding the file");
        return Staged::Waiting;
    }
    let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let kept = free_name(folder, &format!("{name}.replaced-{}", stamp()));
    match swap_in_restore(path, &pending, &kept) {
        Ok(had_file) => Staged::Restored(had_file.then(|| kept.file_name().unwrap_or_default().to_string_lossy().into_owned())),
        Err(err) => {
            eprintln!("staged ducky.db restore could not be applied yet: {err}");
            Staged::Waiting
        }
    }
}

/// `db._swap_in_restore`, all or nothing: ducky.db, then its WAL and SHM, moved to `kept`,
/// then the staged file renamed into place. The WAL travels with its file (an app killed
/// before a checkpoint keeps its latest commits there), and SQLite drops a WAL it finds
/// beside a missing file: so when any step fails, everything moved is put back. True when
/// there was a file to keep.
fn swap_in_restore(path: &Path, pending: &Path, kept: &Path) -> std::io::Result<bool> {
    let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let kept_name = kept.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
    let swapped = (|| {
        for suffix in ["", "-wal", "-shm"] {
            let src = path.with_file_name(format!("{name}{suffix}"));
            if src.exists() {
                let dst = kept.with_file_name(format!("{kept_name}{suffix}"));
                replace_retrying(&src, &dst)?;
                moved.push((src, dst));
            }
        }
        replace_retrying(pending, path)
    })();
    match swapped {
        Ok(()) => Ok(!moved.is_empty()),
        Err(err) => {
            for (src, dst) in moved.into_iter().rev() {
                if let Err(back) = replace_retrying(&dst, &src) {
                    eprintln!("could not put {} back after a failed restore swap: {back}", src.display());
                }
            }
            Err(err)
        }
    }
}

/// The Database tab's `last_restore` line for what this open did with a staged backup.
fn note_staged(path: &Path, staged: Staged) {
    if matches!(staged, Staged::Nothing | Staged::Waiting) {
        return;
    }
    let written = (|| -> rusqlite::Result<()> {
        let conn = Connection::open(path)?;
        conn.busy_timeout(conn::BUSY_TIMEOUT)?;
        let note = match staged {
            Staged::Nothing | Staged::Waiting => return Ok(()),
            Staged::Restored(kept) => {
                let from = conn.query_row("SELECT value FROM meta WHERE key=?1", [RESTORE_FROM_KEY], |row| row.get::<_, String>(0)).optional()?;
                conn.execute("DELETE FROM meta WHERE key=?1", [RESTORE_FROM_KEY])?;
                let kept = kept.map_or("there was no ducky.db to keep".to_string(), |kept| format!("the file it replaced is kept as {kept}"));
                format!("{}: restored as asked; {kept}", from.unwrap_or_else(|| "the staged backup".into()))
            }
            Staged::SetAside(aside, why) => format!("the staged backup was not restored ({why}); it is kept as {aside} and ducky.db is unchanged"),
        };
        conn.execute("INSERT OR REPLACE INTO meta(key, value, updated) VALUES (?1, ?2, ?3)", (LAST_RESTORE_KEY, note, now()))?;
        Ok(())
    })();
    if let Err(err) = written {
        eprintln!("could not note the staged restore for the Database tab: {err}");
    }
}

/// The snapshot opens read-only and passes the full check: only such a copy replaces ducky.db.
fn snapshot_passes(snapshot: &Path) -> bool {
    let checked = Connection::open_with_flags(snapshot, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .and_then(|conn| conn.query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0)));
    checked.is_ok_and(|result| result == "ok")
}

/// True while another process has `path` open (`db._held_elsewhere_settled`): Windows
/// refuses an unshared open then. A handle open for a moment (an antivirus reading the
/// file) gets three tries. Other systems have no such test: false.
fn held_elsewhere(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const SHARING_VIOLATION: i32 = 32;
        for tried in 1..=3u64 {
            match fs::OpenOptions::new().read(true).share_mode(0).open(path) {
                Err(err) if err.raw_os_error() == Some(SHARING_VIOLATION) => {}
                _ => return false,
            }
            if tried < 3 {
                std::thread::sleep(Duration::from_millis(50 * tried));
            }
        }
        true
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

/// The first open of a start, under the open lock (`db._vacuum_if_requested`): rebuild
/// ducky.db once if `backups::request_vacuum` asked for it, only while no other process
/// holds the file; otherwise a later start does it (`waits` counts those). A failure
/// keeps the original whole (VACUUM is one transaction) and is tried again, up to
/// [`VACUUM_MAX_FAILURES`] times. Never fails the open.
/// ponytail: no free-space check first (Python wants twice the file free); a full disk
/// fails the VACUUM, which counts as one of the three tries.
pub fn vacuum_if_requested(path: &Path) {
    let Some(marker) = path.parent().map(|folder| folder.join(VACUUM_PENDING_NAME)) else { return };
    if !marker.is_file() {
        return;
    }
    let state: Value = fs::read(&marker).ok().and_then(|raw| serde_json::from_slice(&raw).ok()).unwrap_or(Value::Null);
    let count = |name: &str| state[name].as_i64().unwrap_or(0);
    let (waits, failures) = (count("waits"), count("failures"));
    let note = |waits: i64, failures: i64| {
        let _ = fs::write(&marker, dumps(&json!({"waits": waits, "failures": failures})));
    };
    if !path.is_file() {
        let _ = fs::remove_file(&marker);
        return;
    }
    if held_elsewhere(path) {
        note(waits + 1, failures);
        return;
    }
    let rebuilt = (|| -> rusqlite::Result<bool> {
        let conn = Connection::open(path)?;
        conn.busy_timeout(conn::BUSY_TIMEOUT)?;
        conn.execute_batch("PRAGMA secure_delete=ON; VACUUM")?;
        // Busy: the rebuilt pages are in the WAL but older frames may remain; next start.
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get::<_, i64>(0)).map(|busy| busy == 0)
    })();
    match rebuilt {
        Ok(true) => {
            let _ = fs::remove_file(&marker);
        }
        Ok(false) => {}
        Err(err) => {
            eprintln!("ducky.db rebuild failed; tried again next start: {err}");
            if failures + 1 >= VACUUM_MAX_FAILURES {
                let _ = fs::remove_file(&marker);
            } else {
                note(waits, failures + 1);
            }
        }
    }
}

/// Above this share of free pages a start rebuilds the file (pruning frees pages, never
/// the file's size).
const SPARSE_FREE_SHARE: f64 = 0.2;

/// Ask for the start-time rebuild ([`vacuum_if_requested`]) when more than
/// [`SPARSE_FREE_SHARE`] of ducky.db's pages are free. True when it asked.
/// ponytail: a file that fails its three rebuilds is asked again at the next start.
pub fn request_vacuum_if_sparse(path: &Path) -> bool {
    let Some(folder) = path.parent().filter(|_| path.is_file()) else { return false };
    let counts = (|| -> rusqlite::Result<(i64, i64)> {
        let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        Ok((conn.query_row("PRAGMA freelist_count", [], |r| r.get(0))?, conn.query_row("PRAGMA page_count", [], |r| r.get(0))?))
    })();
    let Ok((free, pages)) = counts else { return false };
    pages > 0 && free as f64 / pages as f64 > SPARSE_FREE_SHARE && super::backups::request_vacuum(folder).is_ok()
}

/// `Ducky-Backend migrate <ducky.db> [--to N]`: whether it worked, and the one JSON line
/// to print. Run by a process that holds the open lock (the Python backend's first open).
pub fn cli(args: &[String]) -> (bool, String) {
    let asked = match args {
        [path] => Ok((path, head())),
        [path, flag, to] if flag == "--to" => to.parse().map(|to| (path, to)).map_err(|_| Error(format!("--to {to}: not a schema number"))),
        _ => Err(Error("usage: Ducky-Backend migrate <ducky.db> [--to N]".into())),
    };
    match asked.and_then(|(path, to)| upgrade(Path::new(path), to)) {
        Ok(version) => (true, json!({"ok": true, "version": version}).to_string()),
        Err(err) => (false, json!({"ok": false, "error": err.0}).to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A folder of its own per test, removed when the test ends.
    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Dir {
            let dir = std::env::temp_dir().join(format!("ducky-rs-migrate-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Dir(dir)
        }

        fn db(&self) -> PathBuf {
            self.0.join("ducky.db")
        }

        fn copies(&self) -> Vec<String> {
            let found = snapshots(&self.0.join(SNAPSHOT_DIR_NAME));
            found.into_iter().map(|(path, _)| path.file_name().unwrap().to_string_lossy().into_owned()).collect()
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn tables(conn: &Connection) -> i64 {
        conn.query_row("SELECT count(*) FROM sqlite_master WHERE type='table'", [], |row| row.get(0)).unwrap()
    }

    #[test]
    fn a_new_file_gets_every_step_and_a_second_run_changes_nothing() {
        let dir = Dir::new("new");
        assert!(head() >= 28);
        assert_eq!(ensure(&dir.db()), Ok(head()));
        let conn = Connection::open(dir.db()).unwrap();
        let made = tables(&conn);
        assert!(made > 20 && user_version(&conn) == Ok(head()));
        let schema = |conn: &Connection| -> String { conn.query_row("SELECT group_concat(sql, ';') FROM sqlite_master", [], |row| row.get(0)).unwrap() };
        assert!(!schema(&conn).contains('\r'));
        assert_eq!(ensure(&dir.db()), Ok(head()));
        assert_eq!(tables(&conn), made);
        // Nothing to lose yet: no copy was made.
        assert!(dir.copies().is_empty());
    }

    #[test]
    fn steps_end_at_the_asked_version_and_an_upgrade_copies_the_file_first() {
        let dir = Dir::new("to");
        assert_eq!(upgrade(&dir.db(), 3), Ok(3));
        assert!(dir.copies().is_empty());
        assert_eq!(upgrade(&dir.db(), head()), Ok(head()));
        let copies = dir.copies();
        assert!(copies.len() == 1 && copies[0].ends_with("-pre-migrate-v3.db"), "{copies:?}");
        // The copy is the database as it was.
        let copy = Connection::open(dir.0.join(SNAPSHOT_DIR_NAME).join(&copies[0])).unwrap();
        assert_eq!(user_version(&copy), Ok(3));
        assert!(upgrade(&dir.db(), head() + 1).unwrap_err().0.contains("knows schema up to"));
        assert!(upgrade(&dir.db(), 3).unwrap_err().0.contains("newer UEFN-Ducky"));
    }

    #[test]
    fn schema_of_reads_the_committed_version_and_makes_no_file() {
        let dir = Dir::new("schema-of");
        assert_eq!(schema_of(&dir.db()), None);
        assert!(!dir.db().exists());
        upgrade(&dir.db(), 3).unwrap();
        assert_eq!(schema_of(&dir.db()), Some(3));
        // Committed to the WAL, not checkpointed into the file yet: still the new version.
        let writer = conn::open_writer(&dir.db(), conn::BUSY_TIMEOUT).unwrap();
        writer.pragma_update(None, "user_version", 4).unwrap();
        assert_eq!(schema_of(&dir.db()), Some(4));
    }

    #[test]
    fn a_file_from_a_newer_app_is_refused() {
        let dir = Dir::new("newer");
        ensure(&dir.db()).unwrap();
        let conn = Connection::open(dir.db()).unwrap();
        conn.pragma_update(None, "user_version", head() + 1).unwrap();
        let err = ensure(&dir.db()).unwrap_err();
        assert!(err.0.contains(&format!("is at schema {} but this app knows up to {}", head() + 1, head())), "{err}");
    }

    #[test]
    fn retries_take_one_copy_and_only_the_newest_three_are_kept() {
        let dir = Dir::new("copies");
        upgrade(&dir.db(), 2).unwrap();
        let conn = Connection::open(dir.db()).unwrap();
        pre_migrate_copy(&conn, 7).unwrap();
        pre_migrate_copy(&conn, 7).unwrap(); // another process, or a retry
        assert_eq!(dir.copies().len(), 1);
        // A copy its process never finished is not one to rely on.
        let unfinished = dir.0.join(SNAPSHOT_DIR_NAME).join(format!("{}-journal", dir.copies()[0]));
        fs::write(&unfinished, b"").unwrap();
        pre_migrate_copy(&conn, 7).unwrap();
        assert_eq!(dir.copies().len(), 2);
        for version in 8..12 {
            pre_migrate_copy(&conn, version).unwrap();
        }
        let kept = dir.copies();
        assert!(kept.len() == KEEP_SNAPSHOTS && kept.iter().any(|name| name.contains("-pre-migrate-v11")), "{kept:?}");
    }

    #[test]
    fn a_copy_that_fails_is_recorded_and_the_upgrade_still_runs() {
        let dir = Dir::new("full-disk");
        upgrade(&dir.db(), 5).unwrap();
        fs::write(dir.0.join(SNAPSHOT_DIR_NAME), b"in the way").unwrap();
        assert_eq!(upgrade(&dir.db(), head()), Ok(head()));
        let conn = Connection::open(dir.db()).unwrap();
        let note: String = conn.query_row("SELECT value FROM meta WHERE key=?1", [BACKUP_FAILED_KEY], |row| row.get(0)).unwrap();
        let note: serde_json::Value = serde_json::from_str(&note).unwrap();
        assert!(note["from"] == 5 && note["to"] == head() && note["error"].as_str().is_some_and(|e| !e.is_empty()), "{note}");
    }

    #[test]
    fn a_step_that_fails_rolls_back_alone_and_an_applied_one_is_not_run_again() {
        let dir = Dir::new("steps");
        let conn = Connection::open(dir.db()).unwrap();
        let steps = [(1, "CREATE TABLE a(x);"), (2, "CREATE TABLE b(x);\nINSERT INTO nowhere VALUES (1);"), (3, "CREATE TABLE c(x);")];
        assert!(migrate(&conn, &steps).is_err());
        assert!(user_version(&conn) == Ok(1) && tables(&conn) == 1 && conn.is_autocommit());
        // Another process applied step 1 while this one waited: it is skipped, not repeated.
        step(&conn, 1, "CREATE TABLE a(x);").unwrap();
        assert_eq!(migrate(&conn, &steps[..1]), Ok(1));
    }

    #[test]
    fn a_second_opener_waits_for_the_first() {
        let dir = Dir::new("lock");
        let held = open_lock(&dir.0, Duration::ZERO).unwrap();
        let err = open_lock(&dir.0, Duration::from_millis(60)).unwrap_err();
        assert!(err.0.contains("still opening ducky.db"), "{err}");
        drop(held);
        open_lock(&dir.0, Duration::ZERO).unwrap();
    }

    /// A database whose meta row `which` says `backup`, staged the way the Database tab
    /// stages one, and the live file changed to say `current` since.
    fn staged_backup(dir: &Dir) {
        ensure(&dir.db()).unwrap();
        let conn = Connection::open(dir.db()).unwrap();
        conn.execute("INSERT INTO meta(key, value, updated) VALUES ('which', 'backup', 0)", []).unwrap();
        let snapshot = vacuum_into(&conn, &dir.0, "-daily").unwrap();
        conn.execute("UPDATE meta SET value='current' WHERE key='which'", []).unwrap();
        drop(conn);
        let pending = dir.0.join(RESTORE_PENDING_NAME);
        fs::copy(&snapshot, &pending).unwrap();
        let staged = Connection::open(&pending).unwrap();
        staged.execute("INSERT INTO meta(key, value, updated) VALUES (?1, ?2, 0)", (RESTORE_FROM_KEY, snapshot.file_name().unwrap().to_string_lossy())).unwrap();
    }

    fn meta(path: &Path, key: &str) -> Option<String> {
        Connection::open(path).unwrap().query_row("SELECT value FROM meta WHERE key=?1", [key], |row| row.get(0)).optional().unwrap()
    }

    /// The files in the test's folder whose names start with `prefix`.
    fn named(dir: &Dir, prefix: &str) -> Vec<PathBuf> {
        fs::read_dir(&dir.0).unwrap().flatten().map(|entry| entry.path()).filter(|path| path.file_name().unwrap().to_string_lossy().starts_with(prefix)).collect()
    }

    #[test]
    fn a_staged_backup_is_put_in_place_at_the_next_open_and_the_file_it_replaces_is_kept() {
        let dir = Dir::new("restore");
        staged_backup(&dir);
        assert_eq!(ensure(&dir.db()), Ok(head()));
        assert_eq!(meta(&dir.db(), "which").as_deref(), Some("backup"));
        assert!(!dir.0.join(RESTORE_PENDING_NAME).exists());
        let note = meta(&dir.db(), LAST_RESTORE_KEY).unwrap();
        assert!(note.contains("-daily.db: restored as asked") && note.contains("kept as ducky.db.replaced-"), "{note}");
        assert_eq!(meta(&dir.db(), RESTORE_FROM_KEY), None);
        // The replaced file is whole, with what it held when it was set aside.
        let sidecar = |path: &PathBuf| ["-wal", "-shm"].iter().any(|suffix| path.to_string_lossy().ends_with(suffix));
        let kept: Vec<PathBuf> = named(&dir, "ducky.db.replaced-").into_iter().filter(|path| !sidecar(path)).collect();
        assert_eq!(kept.len(), 1, "{kept:?}");
        assert_eq!(meta(&kept[0], "which").as_deref(), Some("current"));
        // Nothing staged: the next open leaves the file alone.
        assert_eq!(ensure(&dir.db()), Ok(head()));
        assert_eq!(meta(&dir.db(), "which").as_deref(), Some("backup"));
    }

    #[test]
    fn a_held_file_opens_as_it_is_and_its_backup_stays_staged() {
        let dir = Dir::new("restore-held");
        staged_backup(&dir);
        if cfg!(windows) {
            let held = Connection::open(dir.db()).unwrap();
            held.query_row("SELECT count(*) FROM sqlite_master", [], |row| row.get::<_, i64>(0)).unwrap();
            assert_eq!(ensure(&dir.db()), Ok(head()));
            assert!(dir.0.join(RESTORE_PENDING_NAME).is_file(), "kept for a later start");
            assert_eq!(meta(&dir.db(), "which").as_deref(), Some("current"));
            assert!(named(&dir, "ducky.db.replaced-").is_empty());
            drop(held);
        }
        assert_eq!(ensure(&dir.db()), Ok(head()));
        assert_eq!(meta(&dir.db(), "which").as_deref(), Some("backup"));
    }

    #[test]
    fn a_damaged_or_newer_staged_backup_is_set_aside_and_the_current_file_opens() {
        let dir = Dir::new("restore-damaged");
        staged_backup(&dir);
        let pending = dir.0.join(RESTORE_PENDING_NAME);
        let garbage = b"not a database at all".repeat(200);
        fs::write(&pending, &garbage).unwrap();
        assert_eq!(ensure(&dir.db()), Ok(head()));
        assert_eq!(meta(&dir.db(), "which").as_deref(), Some("current"));
        assert!(!pending.exists());
        let aside = named(&dir, "ducky.db.restore-failed-");
        assert!(aside.len() == 1 && fs::read(&aside[0]).unwrap() == garbage, "{aside:?}");
        let note = meta(&dir.db(), LAST_RESTORE_KEY).unwrap();
        assert!(note.contains("not restored (it fails its integrity check)") && note.contains("ducky.db is unchanged"), "{note}");
        // One written by a newer app would refuse the open: set aside too, never a lockout.
        let newer = vacuum_into(&Connection::open(dir.db()).unwrap(), &dir.0, "-newer").unwrap();
        fs::copy(&newer, &pending).unwrap();
        Connection::open(&pending).unwrap().pragma_update(None, "user_version", head() + 1).unwrap();
        assert_eq!(ensure(&dir.db()), Ok(head()));
        assert!(!pending.exists() && named(&dir, "ducky.db.restore-failed-").len() == 2);
        assert!(meta(&dir.db(), LAST_RESTORE_KEY).unwrap().contains("newer than this app's"));
    }

    #[test]
    fn a_failed_move_puts_every_file_back_and_keeps_the_backup_staged() {
        let dir = Dir::new("restore-undo");
        let pending = dir.0.join(RESTORE_PENDING_NAME);
        fs::write(dir.db(), b"the live file").unwrap();
        fs::write(dir.0.join("ducky.db-wal"), b"its latest commits").unwrap();
        fs::write(&pending, b"the backup").unwrap();
        // The WAL's new name is taken by a folder with something in it: that move fails.
        let kept = dir.0.join("ducky.db.replaced-x");
        fs::create_dir_all(dir.0.join("ducky.db.replaced-x-wal")).unwrap();
        fs::write(dir.0.join("ducky.db.replaced-x-wal").join("in-the-way"), b"").unwrap();
        assert!(swap_in_restore(&dir.db(), &pending, &kept).is_err());
        assert_eq!(fs::read(dir.db()).unwrap(), b"the live file");
        assert_eq!(fs::read(dir.0.join("ducky.db-wal")).unwrap(), b"its latest commits");
        assert_eq!(fs::read(&pending).unwrap(), b"the backup");
        assert!(!kept.exists());
        // The names of kept files never reuse one taken by an earlier swap.
        assert_eq!(free_name(&dir.0, "ducky.db.replaced-x"), dir.0.join("ducky.db.replaced-x-2"));
    }

    #[test]
    fn an_asked_rebuild_runs_at_the_first_open_and_a_held_file_waits() {
        let dir = Dir::new("vacuum");
        ensure(&dir.db()).unwrap();
        let marker = dir.0.join(VACUUM_PENDING_NAME);
        fs::write(&marker, r#"{"waits": 0, "failures": 0}"#).unwrap();
        if cfg!(windows) {
            let held = Connection::open(dir.db()).unwrap();
            held.query_row("SELECT count(*) FROM sqlite_master", [], |row| row.get::<_, i64>(0)).unwrap();
            ensure(&dir.db()).unwrap();
            assert_eq!(fs::read_to_string(&marker).unwrap(), r#"{"waits": 1, "failures": 0}"#);
            drop(held);
        }
        ensure(&dir.db()).unwrap();
        assert!(!marker.exists());
        // No database: the marker has nothing to rebuild.
        fs::write(&marker, "{}").unwrap();
        vacuum_if_requested(&dir.0.join("none.db"));
        assert!(!marker.exists());
    }

    #[test]
    fn vacuum_is_asked_for_a_file_over_a_fifth_free_only() {
        let free_share = |name: &str, dropped: i64| {
            let dir = Dir::new(name);
            let conn = Connection::open(dir.db()).unwrap();
            conn.execute_batch("PRAGMA journal_mode=DELETE; CREATE TABLE t(x BLOB)").unwrap();
            for _ in 0..100 {
                conn.execute("INSERT INTO t VALUES (zeroblob(4000))", []).unwrap();
            }
            conn.execute("DELETE FROM t WHERE rowid <= ?1", [dropped]).unwrap();
            drop(conn);
            let asked = request_vacuum_if_sparse(&dir.db());
            (asked, dir.0.join(VACUUM_PENDING_NAME).is_file())
        };
        assert_eq!(free_share("sparse", 40), (true, true));
        assert_eq!(free_share("dense", 5), (false, false));
        assert!(!request_vacuum_if_sparse(&std::env::temp_dir().join("ducky-no-such-dir").join("ducky.db")));
    }

    #[test]
    fn an_open_leaves_the_page_scan_to_the_sweep_unless_a_check_failed() {
        let dir = Dir::new("checked");
        ensure(&dir.db()).unwrap();
        let marker = dir.0.join(CHECK_FAILED_NAME);
        let conn = Connection::open(dir.db()).unwrap();
        let record = |result: &str| {
            conn.execute("INSERT OR REPLACE INTO meta(key, value, updated) VALUES (?1, ?2, 0)", (LAST_CHECK_KEY, json!({"result": result, "ts": 0.0}).to_string())).unwrap();
        };
        let checked_at = || {
            let saved = conn.query_row("SELECT value FROM meta WHERE key=?1", [LAST_CHECK_KEY], |row| row.get::<_, String>(0)).unwrap();
            serde_json::from_str::<Value>(&saved).unwrap()["ts"].as_f64().unwrap()
        };
        // No check on record, or a passing one however old (55 s of page reads on a big
        // store, every read waiting): the open doesn't scan.
        assert!(!check_due(&dir.db(), &marker), "never checked: the sweep checks it");
        record("ok");
        assert!(!check_due(&dir.db(), &marker), "an old pass is not a reason to block the start");
        ensure(&dir.db()).unwrap();
        assert_eq!(checked_at(), 0.0, "not checked at open");
        // A failed check on record, or the sweep's marker: the open checks and clears it.
        record("*** in database main ***");
        assert!(check_due(&dir.db(), &marker));
        record("ok");
        fs::write(&marker, "*** in database main ***").unwrap();
        assert!(check_due(&dir.db(), &marker));
        ensure(&dir.db()).unwrap();
        assert!(!marker.exists(), "a passing check clears the marker");
        assert!(checked_at() > 0.0, "checked at open");
        // A file that can't be read is checked (and restored, below).
        fs::write(dir.0.join("junk.db"), b"not a database".repeat(200)).unwrap();
        assert!(check_due(&dir.0.join("junk.db"), &marker));
    }

    #[test]
    fn a_damaged_file_is_replaced_by_the_newest_snapshot() {
        let dir = Dir::new("damaged");
        ensure(&dir.db()).unwrap();
        {
            let conn = Connection::open(dir.db()).unwrap();
            conn.execute("INSERT INTO meta(key, value, updated) VALUES ('kept', 'yes', 0)", []).unwrap();
            vacuum_into(&conn, &dir.0, "-daily").unwrap();
            conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get::<_, i64>(0)).unwrap();
        }
        let garbage = b"this is not a database at all".repeat(200);
        fs::write(dir.db(), &garbage).unwrap();
        assert_eq!(ensure(&dir.db()), Ok(head()));
        let conn = Connection::open(dir.db()).unwrap();
        let kept: String = conn.query_row("SELECT value FROM meta WHERE key='kept'", [], |row| row.get(0)).unwrap();
        let why: String = conn.query_row("SELECT value FROM meta WHERE key=?1", [LAST_RESTORE_KEY], |row| row.get(0)).unwrap();
        assert!(kept == "yes" && why.contains("-daily.db: error:"), "{why}");
        assert_eq!(fs::read(dir.0.join("ducky.db.corrupt")).unwrap(), garbage);
        // A file that passes is left alone; one with nothing to restore from fails the open.
        drop(conn);
        assert_eq!(ensure(&dir.db()), Ok(head()));
        fs::remove_dir_all(dir.0.join(SNAPSHOT_DIR_NAME)).unwrap();
        fs::write(dir.db(), &garbage).unwrap();
        assert!(ensure(&dir.db()).unwrap_err().0.contains("no snapshot exists"));
        assert_eq!(fs::read(dir.db()).unwrap(), garbage);
    }

    #[test]
    fn a_bad_snapshot_is_skipped_and_an_earlier_corrupt_copy_is_kept() {
        let dir = Dir::new("bad-snapshots");
        ensure(&dir.db()).unwrap();
        let snaps = dir.0.join(SNAPSHOT_DIR_NAME);
        let good = {
            let conn = Connection::open(dir.db()).unwrap();
            conn.execute("INSERT INTO meta(key, value, updated) VALUES ('kept', 'yes', 0)", []).unwrap();
            vacuum_into(&conn, &dir.0, "-good").unwrap()
        };
        // Two newer copies that are not databases at all.
        std::thread::sleep(Duration::from_millis(1100));
        for bad in ["ducky-29990101-000000-bad1.db", "ducky-29990101-000001-bad2.db"] {
            fs::write(snaps.join(bad), b"not a database".repeat(100)).unwrap();
        }
        let garbage = b"the person's damaged data".repeat(200);
        fs::write(dir.0.join("ducky.db.corrupt"), b"an older damaged copy").unwrap();
        let _ = fs::remove_file(dir.0.join("ducky.db-wal"));
        let _ = fs::remove_file(dir.0.join("ducky.db-shm"));
        fs::write(dir.db(), &garbage).unwrap();
        assert_eq!(ensure(&dir.db()), Ok(head()));
        let conn = Connection::open(dir.db()).unwrap();
        let why: String = conn.query_row("SELECT value FROM meta WHERE key=?1", [LAST_RESTORE_KEY], |row| row.get(0)).unwrap();
        assert!(why.starts_with(&good.file_name().unwrap().to_string_lossy().into_owned()), "{why}");
        assert_eq!(fs::read(dir.0.join("ducky.db.corrupt")).unwrap(), b"an older damaged copy", "never replaced");
        assert_eq!(fs::read(dir.0.join("ducky.db.corrupt-2")).unwrap(), garbage);
    }

    #[test]
    fn a_sealed_snapshot_is_never_opened_and_the_reason_names_it_when_no_plain_one_passes() {
        let dir = Dir::new("sealed-only");
        ensure(&dir.db()).unwrap();
        let (sealed, plain) = {
            let conn = Connection::open(dir.db()).unwrap();
            let sealed = vacuum_into(&conn, &dir.0, "-before-sealing").unwrap();
            std::thread::sleep(Duration::from_millis(1100));
            conn.execute("INSERT INTO meta(key, value, updated) VALUES ('kept', 'yes', 0)", []).unwrap();
            (sealed, vacuum_into(&conn, &dir.0, "-sealed").unwrap())
        };
        assert!(super::super::sealed_file::seal_file(&sealed, "acct-1", &[9u8; 32]).unwrap());
        let garbage = b"the person's damaged data".repeat(200);
        let _ = fs::remove_file(dir.0.join("ducky.db-wal"));
        let _ = fs::remove_file(dir.0.join("ducky.db-shm"));
        fs::write(dir.db(), &garbage).unwrap();
        // The plain copy made after sealing is the one restored.
        assert_eq!(ensure(&dir.db()), Ok(head()));
        assert!(meta(&dir.db(), LAST_RESTORE_KEY).unwrap().starts_with(&plain.file_name().unwrap().to_string_lossy().into_owned()));
        // Only the sealed one left: nothing moves, and the reason says why.
        fs::remove_file(&plain).unwrap();
        fs::write(dir.db(), &garbage).unwrap();
        let err = ensure(&dir.db()).unwrap_err();
        assert!(err.0.contains("the snapshots left (1) are sealed for an account") && err.0.contains("sign in"), "{err}");
        assert_eq!(fs::read(dir.db()).unwrap(), garbage);
        assert!(sealed.is_file());
    }

    #[test]
    fn the_newest_pre_upgrade_copy_outlives_the_rotation() {
        let dir = Dir::new("rotation");
        ensure(&dir.db()).unwrap();
        let conn = Connection::open(dir.db()).unwrap();
        let pre = vacuum_into(&conn, &dir.0, "-pre-migrate-v1").unwrap();
        for _ in 0..KEEP_SNAPSHOTS + 2 {
            std::thread::sleep(Duration::from_millis(1100));
            vacuum_into(&conn, &dir.0, "-daily").unwrap();
        }
        assert!(pre.is_file(), "the pre-upgrade copy was rotated out");
        assert_eq!(snapshots(&dir.0.join(SNAPSHOT_DIR_NAME)).len(), KEEP_SNAPSHOTS + 1);
    }

    #[test]
    fn the_command_answers_one_json_line() {
        let dir = Dir::new("cli");
        let path = dir.db().to_string_lossy().into_owned();
        assert_eq!(cli(&[path.clone(), "--to".into(), "2".into()]), (true, r#"{"ok":true,"version":2}"#.to_string()));
        assert_eq!(cli(std::slice::from_ref(&path)), (true, format!(r#"{{"ok":true,"version":{}}}"#, head())));
        assert_eq!(cli(&[path, "--to".into(), "x".into()]), (false, r#"{"ok":false,"error":"--to x: not a schema number"}"#.to_string()));
        assert!(!cli(&[]).0);
    }
}
