//! Database recovery through clear and migration (S9.22) on the S8.50 desktop fixture.
//!
//! Mounted as `#[path = "desktop_cases/data.rs"] mod data;` in `desktop_cases.rs`, so:
//!
//! | run | filter | cases |
//! |---|---|---|
//! | build / CI | `data::model::data_` plus `data::data_` | every case on [`Model`], and on the broken model it must fail |
//! | final test (S9.22) | `cargo test -p backend --test desktop_cases -- --ignored data::live::data_` | every case on Ducky's own store ([`product`]) |
//!
//! Each scenario is written once against [`Store`] and returns `Err(why)` on a wrong outcome.
//!
//! The live store ([`Live`]) is the real product: it starts `Ducky-Backend --port 0` with its
//! home and app data in the run's own folder (`DUCKY_TESTS_ISOLATED_APPDATA=1`), opens one MCP
//! session per made-up chat and calls the agents' `sandbox_*` tools (`/mcp`) and the Sandbox
//! tab's methods (`/__panel_api/<method>`). Each store is one S8.50 stack in that chat's
//! sandbox; orders are read through the fixture app on the stack's own 127.0.0.1 endpoint.
//! [`PRODUCT_CALLS`] names the one product call behind every [`Store`] method. A call this
//! Ducky lacks (a `Missing` row, an `unsupported` panel answer, an unknown tool) marks the
//! case untested: it fails naming the call, even when the scenario expected a refusal there.
//! No backend binary also fails as untested; a PC with no Linux image platform prints
//! `SKIP <case>: <why>`. Before its first engine call a live case asks `sandbox_open` once:
//! no engine on this PC prints `<case> ... unsupported here: <the product's reason>` and
//! returns, unless `WALLS_LIVE_REQUIRE_VM` is set, which makes it a failure.
//! Records land in `$CARGO_TARGET_TMPDIR/data-records/`.
//!
//! Environment (all optional): `WALLS_LIVE_REQUIRE_VM` (this PC must have an engine),
//! `WALLS_LIVE_BACKEND` (the backend binary), `WALLS_LIVE_DATA`
//! (a prepared data folder's parent, as in `walls_live`; then the backups live outside the
//! run's folder and `corrupt` refuses to touch them, so that case reads untested).

use super::support::*;
use backend::sandbox::vm::uninstall::windows_data;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

pub type R<T> = Result<T, String>;
pub type Notes = Map<String, Value>;
pub type Scenario = fn(&mut dyn Store, &mut Notes) -> R<()>;
/// The product calls a live case found missing; any entry fails the case.
pub type Untested = Arc<Mutex<Vec<String>>>;

/// The filters the S9.22 harness runs; each must match at least one case.
pub const FILTERS: &[&str] = &["data::live::data_", "data::model::data_"];
pub const MODEL_LIMIT: Duration = Duration::from_secs(30);
/// One live case: brings stacks up in a fresh backend (an engine may set up on first use).
/// On macOS the test VM has one CPU (GitHub's Mac runner): a stack up takes minutes there, and
/// the attach case, six stack ups, ran past 45 minutes on its own.
pub const LIVE_LIMIT: Duration = Duration::from_secs(if cfg!(target_os = "macos") { 90 * 60 } else { 45 * 60 });
const CALL: Duration = Duration::from_secs(120);
const UP: Duration = Duration::from_secs(15 * 60);
const READY: Duration = Duration::from_secs(180);
const PREVIEW_WAIT: Duration = Duration::from_secs(5 * 60);
/// The retention case's line: the product has no backup prune in this version.
pub const RETENTION_UNSUPPORTED: &str = "UNSUPPORTED: backup retention: the product keeps every backup (not in this version)";

// ---------------------------------------------------------------- the seam

/// What happens to the running project between writing and reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Life {
    StopStart,
    DownUp,
    /// The containers are removed; the named volume stays.
    Remove,
    /// The chat's sandbox is cleared; its named volumes are retained (S7.15) and come back.
    Clear,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    Interrupt,
    DiskFull,
}

/// One database store of the fixture (a named volume) seen through the application. [`Live`]
/// implements it on the product for the live run; [`Model`] for the plain one.
pub trait Store: Send {
    fn insert(&mut self, store: &str, row: &Value) -> R<()>;
    /// Flushes the database and stops the writer.
    fn checkpoint(&mut self, store: &str) -> R<()>;
    /// `/orders/<id>` through the API, or None when the store has no such order.
    fn read(&self, store: &str, id: i64) -> R<Option<String>>;
    /// `/hash` of the store's rows.
    fn hash(&self, store: &str) -> R<String>;
    /// The stores this run owns (leftovers included), never foreign ones.
    fn stores(&self) -> R<Vec<String>>;
    fn life(&mut self, store: &str, step: Life) -> R<()>;
    fn backup(&mut self, store: &str, protect: bool) -> R<String>;
    fn backups(&self) -> R<Vec<String>>;
    /// Test hook: changes the archive's bytes, in this run's own folder only.
    fn corrupt(&mut self, backup: &str) -> R<()>;
    /// Restores into a fresh store only; validates the file and row hashes first.
    fn restore(&mut self, backup: &str, into: &str) -> R<()>;
    fn migrate(&mut self, store: &str, fault: Option<Fault>) -> R<()>;
    /// Test hook: leaves a half-done migration behind, as a run that died would.
    fn plant_stale(&mut self, store: &str) -> R<()>;
    /// What the app does at start: removes this run's own leftovers.
    fn recover(&mut self) -> R<()>;
    /// Mounts `store`'s volume into the target `who` (another stack of the chat): read-only when
    /// `who` starts with `reader`, read-write otherwise.
    fn attach(&mut self, store: &str, who: &str) -> R<()>;
    fn detach(&mut self, store: &str, who: &str) -> R<()>;
    /// The rows hash the target `who` reads through its attach of `store`.
    fn read_attached(&self, store: &str, who: &str) -> R<String>;
    /// Stops and starts the target `who`'s container.
    fn restart_target(&mut self, who: &str) -> R<()>;
    /// The confirmation that deletes `store` now; any change makes it stale.
    fn confirm(&self, store: &str) -> R<String>;
    fn delete(&mut self, store: &str, confirm: &str) -> R<()>;
    /// Test hook: a store with a similar name that another owner holds, with a sentinel.
    fn plant_foreign(&mut self, name: &str) -> R<()>;
    fn foreign_intact(&self, name: &str) -> R<bool>;
    /// Automatic prune: keeps the newest `keep` unprotected backups and every protected one.
    fn prune(&mut self, keep: usize) -> R<Vec<String>>;
    /// What a cleanup would remove (offered) and the stores it lists as kept, removing nothing.
    fn cleanup_preview(&mut self) -> R<(Vec<String>, Vec<String>)>;
    /// Uninstall simulation: stores and unprotected backups go, protected backups stay.
    fn uninstall(&mut self) -> R<()>;
}

// ---------------------------------------------------------------- the scenarios

const MAIN: &str = "main";
const COPY: &str = "copy";
const OTHER: &str = "other";

fn check(ok: bool, why: impl Into<String>) -> R<()> {
    if ok {
        Ok(())
    } else {
        Err(why.into())
    }
}

fn probe() -> Value {
    json!({"id": 900, "item": "recovery probe", "qty": 1, "unit_cents": 100})
}

fn seed_rows() -> Vec<Value> {
    json_file("seed/orders.json").as_array().unwrap().clone()
}

fn order_42_v1() -> String {
    json_file("expected.json")["order_42"]["v1"].as_str().unwrap().to_owned()
}

fn has(s: &dyn Store, store: &str) -> R<bool> {
    Ok(s.stores()?.iter().any(|x| x == store))
}

/// Seeds `main`, inserts the probe order, checkpoints and notes the hash.
fn seeded(s: &mut dyn Store, n: &mut Notes) -> R<String> {
    for row in seed_rows() {
        s.insert(MAIN, &row)?;
    }
    s.insert(MAIN, &probe())?;
    s.checkpoint(MAIN)?;
    let h = s.hash(MAIN)?;
    n.insert("hash_before".into(), h.clone().into());
    Ok(h)
}

/// Order 42 and the probe read back through the app from `store`, with the hash `h`.
fn intact(s: &dyn Store, store: &str, h: &str) -> R<()> {
    check(has(s, store)?, format!("{store} is gone"))?;
    check(s.hash(store)? == h, format!("{store}: rows changed"))?;
    check(s.read(store, 42)? == Some(order_42_v1()), format!("{store}: order 42 lost or changed"))?;
    check(s.read(store, 900)? == Some(order_json(&probe(), 1)), format!("{store}: the inserted order is lost"))
}

fn after(s: &dyn Store, n: &mut Notes, store: &str) -> R<()> {
    n.insert("hash_after".into(), s.hash(store)?.into());
    Ok(())
}

fn life_case(s: &mut dyn Store, n: &mut Notes, step: Life) -> R<()> {
    let h = seeded(s, n)?;
    s.life(MAIN, step)?;
    intact(s, MAIN, &h).map_err(|e| format!("{step:?}: {e}"))?;
    after(s, n, MAIN)
}

fn stop_start(s: &mut dyn Store, n: &mut Notes) -> R<()> {
    life_case(s, n, Life::StopStart)
}
fn down_up(s: &mut dyn Store, n: &mut Notes) -> R<()> {
    life_case(s, n, Life::DownUp)
}
fn removal(s: &mut dyn Store, n: &mut Notes) -> R<()> {
    life_case(s, n, Life::Remove)
}
fn sandbox_clear(s: &mut dyn Store, n: &mut Notes) -> R<()> {
    life_case(s, n, Life::Clear)
}

fn restore_and_switch(s: &mut dyn Store, n: &mut Notes) -> R<()> {
    let h = seeded(s, n)?;
    let b = s.backup(MAIN, false)?;
    s.restore(&b, COPY)?;
    check(s.hash(COPY)? == h, "the restored copy's rows differ")?;
    check(s.restore(&b, COPY).is_err(), "restore overwrote a store that was not fresh")?;
    // A restore into another store lands in the volume that store's stack mounts: its app reads
    // the restored rows with nothing to switch, and the original is untouched.
    intact(s, COPY, &h)?;
    intact(s, MAIN, &h).map_err(|e| format!("the original changed: {e}"))?;
    after(s, n, COPY)
}

fn migration_fault(s: &mut dyn Store, n: &mut Notes, fault: Fault) -> R<()> {
    let h = seeded(s, n)?;
    check(s.migrate(MAIN, Some(fault)).is_err(), format!("{fault:?}: the migration reported success"))?;
    s.recover()?;
    let left = s.stores()?;
    check(left == [MAIN], format!("{fault:?}: left {left:?}"))?;
    intact(s, MAIN, &h).map_err(|e| format!("{fault:?}: the original was not recovered: {e}"))?;
    s.migrate(MAIN, None)?;
    intact(s, MAIN, &h)?;
    after(s, n, MAIN)
}

fn interrupted_migration(s: &mut dyn Store, n: &mut Notes) -> R<()> {
    migration_fault(s, n, Fault::Interrupt)
}
fn full_disk(s: &mut dyn Store, n: &mut Notes) -> R<()> {
    migration_fault(s, n, Fault::DiskFull)
}

fn corrupt_archive(s: &mut dyn Store, n: &mut Notes) -> R<()> {
    let h = seeded(s, n)?;
    let bad = s.backup(MAIN, false)?;
    s.corrupt(&bad)?;
    check(s.restore(&bad, COPY).is_err(), "a corrupt archive restored")?;
    check(!has(s, COPY)?, "the refused restore left a store")?;
    intact(s, MAIN, &h)?;
    let good = s.backup(MAIN, false)?;
    s.restore(&good, COPY)?;
    intact(s, COPY, &h)?;
    after(s, n, COPY)
}

fn stale_state(s: &mut dyn Store, n: &mut Notes) -> R<()> {
    let h = seeded(s, n)?;
    s.plant_stale(MAIN)?;
    s.recover()?;
    let left = s.stores()?;
    check(left == [MAIN], format!("a dead run's leftover stayed: {left:?}"))?;
    s.migrate(MAIN, None)?;
    intact(s, MAIN, &h)?;
    after(s, n, MAIN)
}

fn stale_confirmation(s: &mut dyn Store, n: &mut Notes) -> R<()> {
    let h = seeded(s, n)?;
    let b = s.backup(MAIN, false)?;
    s.restore(&b, COPY)?;
    let old = s.confirm(COPY)?;
    // A backup changes no store, so it leaves a confirmation current. A new store of the chat
    // is a change: the confirmation taken before it is stale.
    s.backup(MAIN, false)?;
    s.restore(&b, OTHER)?;
    check(s.delete(COPY, &old).is_err(), "a stale confirmation deleted a store")?;
    check(s.delete(COPY, "yes").is_err(), "a wrong confirmation deleted a store")?;
    intact(s, COPY, &h)?;
    // A current confirmation deletes only the store it named.
    let now = s.confirm(OTHER)?;
    s.delete(OTHER, &now)?;
    check(!has(s, OTHER)?, "a current confirmation didn't delete its store")?;
    intact(s, COPY, &h)?;
    intact(s, MAIN, &h)?;
    after(s, n, COPY)
}

fn concurrent_attach(s: &mut dyn Store, n: &mut Notes) -> R<()> {
    let h = seeded(s, n)?;
    s.attach(MAIN, "writer-a")?;
    check(s.attach(MAIN, "writer-b").is_err(), "two writers attached to one store")?;
    s.attach(MAIN, "reader-c").map_err(|e| format!("a reader beside one writer was refused: {e}"))?;
    s.detach(MAIN, "reader-c")?;
    s.detach(MAIN, "writer-a")?;
    s.attach(MAIN, "writer-b")?;
    s.detach(MAIN, "writer-b")?;
    intact(s, MAIN, &h)?;
    after(s, n, MAIN)
}

/// Another stack of the chat reads the first one's rows through a read-only attach.
fn attach_reads(s: &mut dyn Store, n: &mut Notes) -> R<()> {
    let h = seeded(s, n)?;
    s.attach(MAIN, "reader-peer")?;
    check(s.read_attached(MAIN, "reader-peer")? == h, "the second stack doesn't read the first one's rows through the attach")?;
    s.detach(MAIN, "reader-peer")?;
    intact(s, MAIN, &h)?;
    after(s, n, MAIN)
}

/// The attach outlives a stop and start of its target.
fn attach_survives(s: &mut dyn Store, n: &mut Notes) -> R<()> {
    let h = seeded(s, n)?;
    s.attach(MAIN, "reader-peer")?;
    check(s.read_attached(MAIN, "reader-peer")? == h, "the target doesn't read the attached rows")?;
    s.restart_target("reader-peer")?;
    check(s.read_attached(MAIN, "reader-peer").is_ok_and(|x| x == h), "a stop and start of the target dropped the attach")?;
    s.detach(MAIN, "reader-peer")?;
    intact(s, MAIN, &h)?;
    after(s, n, MAIN)
}

fn foreign_cleanup(s: &mut dyn Store, n: &mut Notes) -> R<()> {
    let h = seeded(s, n)?;
    let foreign = format!("{MAIN}-old");
    s.plant_foreign(&foreign)?;
    let c = s.confirm(&foreign)?;
    check(s.delete(&foreign, &c).is_err(), "deleted a similarly named foreign store")?;
    check(!s.cleanup_preview()?.0.contains(&foreign), "the cleanup preview lists a foreign store")?;
    check(s.foreign_intact(&foreign)?, "the foreign sentinel changed")?;
    intact(s, MAIN, &h)?;
    after(s, n, MAIN)
}

/// What must hold whatever the retention: a cleanup never takes a protected backup, and that
/// backup still restores. Unprotected ones are not required to go (Ducky keeps every backup).
fn retention(s: &mut dyn Store, n: &mut Notes) -> R<()> {
    seeded(s, n)?;
    let kept = s.backup(MAIN, true)?;
    let loose: Vec<String> = (0..3).map(|_| s.backup(MAIN, false)).collect::<R<_>>()?;
    n.insert("protected".into(), json!([kept]));
    n.insert("unprotected".into(), json!(loose));
    let removed = s.prune(1)?;
    check(!removed.contains(&kept), format!("the cleanup removed the protected backup: {removed:?}"))?;
    let left = s.backups()?;
    check(left.contains(&kept), "the protected backup is no longer listed")?;
    let h = s.hash(MAIN)?;
    s.restore(&kept, COPY)?;
    intact(s, COPY, &h)
}

fn cleanup_preview(s: &mut dyn Store, n: &mut Notes) -> R<()> {
    let h = seeded(s, n)?;
    let kept = s.backup(MAIN, true)?;
    let loose = s.backup(MAIN, false)?;
    s.restore(&loose, COPY)?;
    let (stores, backups) = (s.stores()?, s.backups()?);
    // Ducky's cleanup never offers a chat's named data or its backups in this version: it
    // lists the data volume as kept, offers none of it, and a preview removes nothing.
    let (offered, retained) = s.cleanup_preview()?;
    check(retained.contains(&MAIN.to_owned()), format!("the preview doesn't list the data volume as kept: {retained:?}"))?;
    let mine = [MAIN.to_owned(), COPY.to_owned(), kept, loose];
    check(!offered.iter().any(|o| mine.contains(o)), format!("the preview offers the chat's data: {offered:?}"))?;
    check(s.stores()? == stores && s.backups()? == backups, "the preview removed something")?;
    intact(s, MAIN, &h)?;
    after(s, n, MAIN)
}

fn uninstall_keeps_backups(s: &mut dyn Store, n: &mut Notes) -> R<()> {
    let h = seeded(s, n)?;
    let kept = s.backup(MAIN, true)?;
    n.insert("protected".into(), json!([kept]));
    s.uninstall()?;
    let (left, kept_now) = (s.stores()?, s.backups()?);
    check(left.is_empty(), format!("uninstall left {left:?}"))?;
    check(kept_now == [kept.clone()], format!("uninstall kept {kept_now:?}"))?;
    // Into a new store of another project: a restore never goes over its source's name.
    s.restore(&kept, COPY)?;
    intact(s, COPY, &h)?;
    check(s.backups()?.contains(&kept), "the protected backup is no longer listed after the restore")?;
    after(s, n, COPY)
}

fn explicit_delete(s: &mut dyn Store, n: &mut Notes) -> R<()> {
    let h = seeded(s, n)?;
    let b = s.backup(MAIN, false)?;
    s.restore(&b, COPY)?;
    let foreign = format!("{COPY}-other");
    s.plant_foreign(&foreign)?;
    let c = s.confirm(MAIN)?;
    check(s.delete(MAIN, &c).is_err(), "deleted the active store")?;
    let c = s.confirm(COPY)?;
    s.delete(COPY, &c)?;
    check(!has(s, COPY)?, "the test copy is still there")?;
    check(s.foreign_intact(&foreign)?, "the foreign store changed")?;
    intact(s, MAIN, &h)?;
    after(s, n, MAIN)
}

// ---------------------------------------------------------------- the fixture model

/// One deliberate defect per scenario: each case must fail on its bug.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bug {
    StopLosesVolume,
    DownDropsVolume,
    RemoveDropsVolume,
    ClearDropsVolume,
    RestoreDropsOriginal,
    MigrateInPlace,
    IgnoreDiskSpace,
    SkipVerify,
    KeepStale,
    StaleToken,
    SharedAttach,
    CleanupByPrefix,
    PruneProtected,
    PreviewDeletes,
    UninstallDropsBackups,
    DeleteAll,
    AttachSeesNothing,
    RestartDropsAttach,
}

struct Backup {
    id: String,
    file_sha: String,
    rows_hash: String,
    protected: bool,
}

/// The stores as owner-marked folders in the run's own folder, the backups beside them.
/// Dropping it drops its [`Run`], which removes that folder and nothing else.
pub struct Model {
    pub run: Run,
    bug: Option<Bug>,
    gen: u64,
    active: String,
    /// Store -> its one read-write attach.
    attached: BTreeMap<String, String>,
    /// Every attach, readers too: target -> store.
    mounts: BTreeMap<String, String>,
    backups: Vec<Backup>,
    /// Backups made so far: each one's id.
    made: u64,
}

const FOREIGN_OWNER: &str = "ducky-fx-foreign-owner";
const STALE: &str = ".migrating";

impl Model {
    pub fn new(bug: Option<Bug>) -> Model {
        let run = Run::new();
        std::fs::create_dir_all(run.root.join("stores")).unwrap();
        std::fs::create_dir_all(run.root.join("backups")).unwrap();
        Model { run, bug, gen: 0, active: MAIN.into(), attached: BTreeMap::new(), mounts: BTreeMap::new(), backups: vec![], made: 0 }
    }

    fn bug(&self, b: Bug) -> bool {
        self.bug == Some(b)
    }

    fn dir(&self, store: &str) -> PathBuf {
        self.run.root.join("stores").join(store)
    }

    fn rows(&self, store: &str) -> R<Vec<Value>> {
        let text = std::fs::read_to_string(self.dir(store).join("orders.json")).map_err(|e| format!("{store}: {e}"))?;
        serde_json::from_str(&text).map_err(|e| format!("{store}: {e}"))
    }

    fn write(&mut self, store: &str, rows: &[Value]) -> R<()> {
        let d = self.dir(store);
        std::fs::create_dir_all(&d).map_err(|e| e.to_string())?;
        std::fs::write(d.join(OWNER_FILE), &self.run.ns).map_err(|e| e.to_string())?;
        std::fs::write(d.join("orders.json"), Value::from(rows.to_vec()).to_string()).map_err(|e| e.to_string())?;
        self.gen += 1;
        Ok(())
    }

    fn drop_store(&self, store: &str) -> R<()> {
        remove_owned(&self.dir(store), &self.run.ns)
    }

    fn archive(&self, id: &str) -> PathBuf {
        self.run.root.join("backups").join(format!("{id}.json"))
    }

    /// The stores whose owner file names this run.
    fn owned(&self) -> Vec<String> {
        let mut out: Vec<String> = std::fs::read_dir(self.run.root.join("stores"))
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| std::fs::read_to_string(e.path().join(OWNER_FILE)).is_ok_and(|o| o == self.run.ns))
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        out.sort();
        out
    }

    fn token(&self, store: &str) -> String {
        format!("delete {store} at {}", self.gen)
    }
}

fn sha(bytes: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(bytes))
}

impl Store for Model {
    fn insert(&mut self, store: &str, row: &Value) -> R<()> {
        let mut rows = self.rows(store).unwrap_or_default();
        rows.retain(|r| r["id"] != row["id"]);
        rows.push(row.clone());
        self.write(store, &rows)
    }

    fn checkpoint(&mut self, store: &str) -> R<()> {
        self.rows(store).map(|_| ())
    }

    fn read(&self, store: &str, id: i64) -> R<Option<String>> {
        Ok(self.rows(store)?.iter().find(|r| r["id"].as_i64() == Some(id)).map(|r| order_json(r, 1)))
    }

    fn hash(&self, store: &str) -> R<String> {
        Ok(data_hash(&self.rows(store)?))
    }

    fn stores(&self) -> R<Vec<String>> {
        Ok(self.owned())
    }

    fn life(&mut self, store: &str, step: Life) -> R<()> {
        let lost = match step {
            Life::StopStart => self.bug(Bug::StopLosesVolume),
            Life::DownUp => self.bug(Bug::DownDropsVolume),
            Life::Remove => self.bug(Bug::RemoveDropsVolume),
            Life::Clear => {
                self.attached.clear();
                self.mounts.clear();
                self.bug(Bug::ClearDropsVolume)
            }
        };
        if lost {
            self.drop_store(store)?;
        }
        Ok(())
    }

    fn backup(&mut self, store: &str, protect: bool) -> R<String> {
        let rows = self.rows(store)?;
        // As Ducky's: a backup changes no store, so it doesn't move the confirmation's generation.
        let id = format!("b{}", self.made);
        self.made += 1;
        let bytes = Value::from(rows.clone()).to_string();
        std::fs::write(self.archive(&id), &bytes).map_err(|e| e.to_string())?;
        self.backups.push(Backup { id: id.clone(), file_sha: sha(bytes.as_bytes()), rows_hash: data_hash(&rows), protected: protect });
        Ok(id)
    }

    fn backups(&self) -> R<Vec<String>> {
        Ok(self.backups.iter().map(|b| b.id.clone()).collect())
    }

    fn corrupt(&mut self, backup: &str) -> R<()> {
        let path = self.archive(backup);
        let text = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
        let mut rows: Vec<Value> = serde_json::from_str(&text).map_err(|e| e.to_string())?;
        rows[0]["qty"] = (rows[0]["qty"].as_i64().unwrap_or_default() + 1).into();
        std::fs::write(&path, Value::from(rows).to_string()).map_err(|e| e.to_string())
    }

    fn restore(&mut self, backup: &str, into: &str) -> R<()> {
        if self.owned().iter().any(|s| s == into) {
            return Err(format!("{into} is not a fresh store"));
        }
        let b = self.backups.iter().find(|b| b.id == backup).ok_or_else(|| format!("no backup {backup}"))?;
        let (file_sha, rows_hash) = (b.file_sha.clone(), b.rows_hash.clone());
        let bytes = std::fs::read(self.archive(backup)).map_err(|e| e.to_string())?;
        let verify = !self.bug(Bug::SkipVerify);
        if verify && sha(&bytes) != file_sha {
            return Err(format!("{backup} is corrupt: its file hash changed"));
        }
        let rows: Vec<Value> = serde_json::from_slice(&bytes).map_err(|e| format!("{backup} is corrupt: {e}"))?;
        if verify && data_hash(&rows) != rows_hash {
            return Err(format!("{backup} is corrupt: its rows changed"));
        }
        self.write(into, &rows)?;
        if self.bug(Bug::RestoreDropsOriginal) {
            self.drop_store(&self.active)?;
        }
        Ok(())
    }

    fn migrate(&mut self, store: &str, fault: Option<Fault>) -> R<()> {
        let temp = format!("{store}{STALE}");
        if self.owned().contains(&temp) {
            return Err(format!("{temp} is left from an earlier run: recover first"));
        }
        let rows = self.rows(store)?;
        if self.bug(Bug::MigrateInPlace) {
            self.write(store, &rows[1..])?;
        }
        if fault == Some(Fault::DiskFull) && !self.bug(Bug::IgnoreDiskSpace) {
            return Err("disk full: the migration needs room for a second copy".into());
        }
        let migrated: Vec<Value> = rows
            .iter()
            .map(|r| {
                let mut r = r.clone();
                r["note"] = "".into();
                r
            })
            .collect();
        let stopped = fault == Some(Fault::Interrupt);
        let half = if stopped { &migrated[..1] } else { &migrated[..] };
        self.write(&temp, half)?;
        if stopped {
            return Err(format!("{fault:?}: the migration stopped half way"));
        }
        self.drop_store(store)?;
        std::fs::rename(self.dir(&temp), self.dir(store)).map_err(|e| e.to_string())
    }

    fn plant_stale(&mut self, store: &str) -> R<()> {
        let rows = self.rows(store)?;
        self.write(&format!("{store}{STALE}"), &rows[..1])
    }

    fn recover(&mut self) -> R<()> {
        if self.bug(Bug::KeepStale) {
            return Ok(());
        }
        for s in self.owned().into_iter().filter(|s| s.ends_with(STALE)) {
            self.drop_store(&s)?;
        }
        Ok(())
    }

    fn attach(&mut self, store: &str, who: &str) -> R<()> {
        self.rows(store)?;
        if !who.starts_with("reader") {
            if let Some(other) = self.attached.get(store).filter(|o| *o != who) {
                if !self.bug(Bug::SharedAttach) {
                    return Err(format!("{store} is attached to {other}"));
                }
            }
            self.attached.insert(store.into(), who.into());
        }
        self.mounts.insert(who.into(), store.into());
        Ok(())
    }

    fn detach(&mut self, store: &str, who: &str) -> R<()> {
        if self.attached.get(store).is_some_and(|w| w == who) {
            self.attached.remove(store);
        }
        if self.mounts.get(who).is_some_and(|s| s == store) {
            self.mounts.remove(who);
        }
        Ok(())
    }

    fn read_attached(&self, store: &str, who: &str) -> R<String> {
        if self.mounts.get(who).is_none_or(|s| s != store) {
            return Err(format!("{who} has no attach of {store}"));
        }
        if self.bug(Bug::AttachSeesNothing) {
            return Ok(data_hash(&[]));
        }
        self.hash(store)
    }

    fn restart_target(&mut self, who: &str) -> R<()> {
        if self.bug(Bug::RestartDropsAttach) {
            self.mounts.remove(who);
            self.attached.retain(|_, w| w != who);
        }
        Ok(())
    }

    fn confirm(&self, store: &str) -> R<String> {
        Ok(self.token(store))
    }

    fn delete(&mut self, store: &str, confirm: &str) -> R<()> {
        let fresh = confirm == self.token(store) || (self.bug(Bug::StaleToken) && confirm.starts_with(&format!("delete {store} ")));
        if !fresh {
            return Err(format!("stale or wrong confirmation for {store}"));
        }
        if store == self.active {
            return Err(format!("{store} is the active store"));
        }
        if let Some(who) = self.attached.get(store).or_else(|| self.mounts.iter().find(|(_, s)| *s == store).map(|(w, _)| w)) {
            return Err(format!("{store} is attached to {who}"));
        }
        if !self.dir(store).exists() {
            return Err(format!("no store {store}"));
        }
        self.gen += 1;
        if self.bug(Bug::CleanupByPrefix) {
            return std::fs::remove_dir_all(self.dir(store)).map_err(|e| e.to_string());
        }
        if self.bug(Bug::DeleteAll) {
            for s in self.owned() {
                self.drop_store(&s)?;
            }
            return Ok(());
        }
        self.drop_store(store)
    }

    fn plant_foreign(&mut self, name: &str) -> R<()> {
        let d = self.dir(name);
        std::fs::create_dir_all(&d).map_err(|e| e.to_string())?;
        std::fs::write(d.join(OWNER_FILE), FOREIGN_OWNER).map_err(|e| e.to_string())?;
        std::fs::write(d.join("sentinel"), "keep").map_err(|e| e.to_string())
    }

    fn foreign_intact(&self, name: &str) -> R<bool> {
        let d = self.dir(name);
        Ok(std::fs::read_to_string(d.join("sentinel")).is_ok_and(|s| s == "keep") && std::fs::read_to_string(d.join(OWNER_FILE)).is_ok_and(|o| o == FOREIGN_OWNER))
    }

    fn prune(&mut self, keep: usize) -> R<Vec<String>> {
        let skip_protected = !self.bug(Bug::PruneProtected);
        let candidates: Vec<String> = self.backups.iter().filter(|b| !(skip_protected && b.protected)).map(|b| b.id.clone()).collect();
        let removed: Vec<String> = candidates[..candidates.len().saturating_sub(keep)].to_vec();
        for id in &removed {
            std::fs::remove_file(self.archive(id)).map_err(|e| e.to_string())?;
        }
        self.backups.retain(|b| !removed.contains(&b.id));
        Ok(removed)
    }

    fn cleanup_preview(&mut self) -> R<(Vec<String>, Vec<String>)> {
        // As Ducky's: named data and backups are kept, never offered.
        let kept = self.owned();
        if self.bug(Bug::PreviewDeletes) {
            for s in kept.iter().filter(|s| **s != self.active) {
                let _ = self.drop_store(s);
            }
        }
        Ok((Vec::new(), kept))
    }

    fn uninstall(&mut self) -> R<()> {
        for s in self.owned() {
            self.drop_store(&s)?;
        }
        let drop_all = self.bug(Bug::UninstallDropsBackups);
        for b in self.backups.iter().filter(|b| drop_all || !b.protected) {
            std::fs::remove_file(self.archive(&b.id)).map_err(|e| e.to_string())?;
        }
        self.backups.retain(|b| !drop_all && b.protected);
        self.attached.clear();
        self.mounts.clear();
        Ok(())
    }
}

// ---------------------------------------------------------------- the product calls

/// Where one [`Store`] method goes in the product.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Call {
    /// An agent tool over `/mcp`.
    Tool(&'static str),
    /// A Sandbox tab method over `/__panel_api/<method>`.
    Panel(&'static str),
    /// The fixture app on the stack's own 127.0.0.1 endpoint.
    App(&'static str),
    /// A flag of the backend binary.
    Cli(&'static str),
    /// A file in this run's own folder (the seed a stack loads, the test hooks).
    File(&'static str),
    /// No product call on main: the case is untested, never passed and never skipped.
    Missing(&'static str),
}

/// Every [`Store`] method (keep in step with the trait).
pub const STORE_METHODS: &[&str] = &[
    "insert", "checkpoint", "read", "hash", "stores", "life", "backup", "backups", "corrupt", "restore", "migrate", "plant_stale", "recover", "attach",
    "detach", "read_attached", "restart_target", "confirm", "delete", "plant_foreign", "foreign_intact", "prune", "cleanup_preview", "uninstall",
];

/// The one product call behind each [`Store`] method (`life` per [`Life`] step).
pub const PRODUCT_CALLS: &[(&str, Call)] = &[
    ("insert", Call::File("<stack>/seed/orders.json, which the stack's seed service loads at checkpoint")),
    ("checkpoint", Call::Tool("sandbox_stack_up")),
    ("read", Call::App("GET /api/orders/<id>")),
    ("hash", Call::App("GET /api/ready")),
    ("stores", Call::Panel("sandbox_volumes")),
    ("life:stop_start", Call::Panel("sandbox_service_action")),
    ("life:down_up", Call::Tool("sandbox_stack_down")),
    ("life:remove", Call::Panel("sandbox_service_action")),
    ("life:clear", Call::Tool("sandbox_clear")),
    ("backup", Call::Panel("sandbox_backup")),
    ("backups", Call::Panel("sandbox_backups")),
    ("corrupt", Call::File("the backup's archive under this run's app data")),
    ("restore", Call::Panel("sandbox_restore_copy")),
    ("migrate", Call::Missing("engine migration (S6.15): project_lifecycle::migrate has no agent tool or panel method on main")),
    ("plant_stale", Call::Missing("a half-done migration (S6.15): main publishes no leftover format to plant")),
    ("recover", Call::Panel("sandbox_recover")),
    ("attach", Call::Tool("sandbox_volume_attach")),
    ("detach", Call::Tool("sandbox_volume_detach")),
    ("read_attached", Call::App("GET /api/ready on the target's stack, its db reading the attached volume")),
    ("restart_target", Call::Panel("sandbox_service_action")),
    ("confirm", Call::Panel("sandbox_volumes")),
    ("delete", Call::Panel("sandbox_volume_remove")),
    ("plant_foreign", Call::Tool("sandbox_stack_up")),
    ("foreign_intact", Call::Panel("sandbox_volumes")),
    ("prune", Call::Panel("sandbox_storage_apply")),
    ("cleanup_preview", Call::Panel("sandbox_storage_preview")),
    ("uninstall", Call::Cli("--remove-sandbox-vm")),
];

/// The product call behind `key`, or why the case is untested.
pub fn need(key: &str) -> R<Call> {
    match PRODUCT_CALLS.iter().find(|(k, _)| *k == key) {
        Some((_, Call::Missing(why))) => Err(format!("untested: {key}: {why}")),
        Some((_, call)) => Ok(*call),
        None => Err(format!("untested: {key} maps to no product call")),
    }
}

pub fn life_key(step: Life) -> &'static str {
    match step {
        Life::StopStart => "life:stop_start",
        Life::DownUp => "life:down_up",
        Life::Remove => "life:remove",
        Life::Clear => "life:clear",
    }
}

// ---------------------------------------------------------------- HTTP and MCP

/// One HTTP/1.1 answer: status, headers, body.
pub type Http = (u16, Vec<(String, String)>, String);

fn http(port: u16, method: &str, path: &str, headers: &[(&str, String)], body: &str, limit: Duration) -> R<Http> {
    let what = |e: std::io::Error| why(&e, limit, &format!("{method} {path}"));
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = std::net::TcpStream::connect_timeout(&addr, limit.min(Duration::from_secs(10))).map_err(what)?;
    stream.set_read_timeout(Some(limit)).map_err(what)?;
    stream.set_write_timeout(Some(limit)).map_err(what)?;
    let mut request = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nContent-Length: {}\r\n", body.len());
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str("\r\n");
    request.push_str(body);
    stream.write_all(request.as_bytes()).map_err(what)?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).map_err(what)?;
    parse_http(&raw)
}

pub fn parse_http(raw: &[u8]) -> R<Http> {
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").ok_or("an HTTP answer with no end of headers")?;
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let mut lines = head.lines();
    let status = lines.next().and_then(|l| l.split_whitespace().nth(1)).and_then(|s| s.parse().ok()).ok_or("an HTTP answer with no status line")?;
    let headers: Vec<(String, String)> = lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string())).collect();
    let mut body = raw[split + 4..].to_vec();
    if headers.iter().any(|(k, v)| k == "transfer-encoding" && v.to_ascii_lowercase().contains("chunked")) {
        body = dechunk(&body).ok_or("a broken chunked body")?;
    }
    Ok((status, headers, String::from_utf8_lossy(&body).into_owned()))
}

fn dechunk(mut rest: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let eol = rest.windows(2).position(|w| w == b"\r\n")?;
        let size = usize::from_str_radix(String::from_utf8_lossy(&rest[..eol]).split(';').next()?.trim(), 16).ok()?;
        rest = &rest[eol + 2..];
        if size == 0 {
            return Some(out);
        }
        out.extend_from_slice(rest.get(..size)?);
        rest = rest.get(size + 2..)?;
    }
}

/// The body, or the last `data:` event of a `text/event-stream` answer.
fn payload(answer: &Http) -> String {
    let stream = answer.1.iter().any(|(k, v)| k == "content-type" && v.contains("event-stream"));
    if !stream {
        return answer.2.clone();
    }
    answer.2.lines().filter_map(|l| l.strip_prefix("data:")).map(str::trim).rfind(|d| !d.is_empty()).unwrap_or_default().to_string()
}

/// A `tools/call` answer: the tool's JSON (or `{"text": ..}`), its refusal, or untested when
/// this Ducky has no such tool.
pub fn tool_answer(tool: &str, rpc: &Value) -> R<Value> {
    let unknown = |text: &str| {
        let lower = text.to_ascii_lowercase();
        lower.contains("unknown tool") || lower.contains("tool not found") || lower.contains("no such tool")
    };
    if let Some(error) = rpc.get("error").filter(|e| e.is_object()) {
        let text = error.to_string();
        return Err(if unknown(&text) { format!("untested: {tool} is not a tool of this Ducky: {text}") } else { format!("{tool}: JSON-RPC error {text}") });
    }
    let result = rpc.get("result").filter(|r| r.is_object()).ok_or_else(|| format!("{tool}: no result in {rpc}"))?;
    let text: Vec<&str> = result["content"].as_array().into_iter().flatten().filter_map(|c| c["text"].as_str()).collect();
    let text = text.join("\n");
    if unknown(&text) {
        return Err(format!("untested: {tool} is not a tool of this Ducky: {text}"));
    }
    let value: Value = serde_json::from_str(&text).unwrap_or_else(|_| json!({"text": text}));
    if result["isError"] == true || value["ok"] == false || value.get("error").is_some_and(|e| !e.is_null() && e != "") {
        return Err(format!("{tool} refused: {text}"));
    }
    Ok(value)
}

/// A `/__panel_api/<method>` answer: the method's reply, its refusal, or untested when this
/// Ducky lacks the method or answers it `unsupported`.
pub fn panel_answer(method: &str, status: u16, body: &str) -> R<Value> {
    if status == 404 {
        return Err(format!("untested: {method} is not a method of this Ducky"));
    }
    let answer: Value = serde_json::from_str(body).map_err(|e| format!("{method}: HTTP {status}: {e}: {body}"))?;
    if answer["ok"] != true {
        return Err(format!("{method}: HTTP {status}: {}", answer["error"].as_str().unwrap_or(body)));
    }
    let reply = answer["result"].clone();
    if reply["code"] == "unsupported" || reply["unavailable"] == true {
        return Err(format!("untested: {method} is not in this Ducky: {}", reply["error"].as_str().unwrap_or_default()));
    }
    if reply["ok"] == false {
        return Err(format!("{method} refused ({}): {}", reply["code"].as_str().unwrap_or("?"), reply["error"].as_str().unwrap_or_default()));
    }
    Ok(reply)
}

static RPC_ID: AtomicU64 = AtomicU64::new(1);

fn rpc(port: u16, session: Option<&str>, identity: Option<&Value>, msg: &Value, limit: Duration) -> R<(Value, Http)> {
    let mut headers = vec![("Content-Type", "application/json".to_string()), ("Accept", "application/json, text/event-stream".to_string()), (MCP_TOKEN_HEADER, mcp_token(port))];
    if let Some(session) = session {
        headers.push(("mcp-session-id", session.to_string()));
    }
    if let Some(identity) = identity {
        headers.push(("x-ducky-identity", identity.to_string()));
    }
    // A call that got no answer names its tool and the limit.
    let answer = http(port, "POST", "/mcp", &headers, &msg.to_string(), limit).map_err(|e| format!("{}: {e}", asked(msg)))?;
    if answer.0 >= 400 {
        return Err(format!("POST /mcp: HTTP {} {}", answer.0, answer.2));
    }
    let text = payload(&answer);
    let value = if text.trim().is_empty() { Value::Null } else { serde_json::from_str(&text).map_err(|e| format!("POST /mcp: {e}: {text}"))? };
    Ok((value, answer))
}

/// One made-up chat's MCP session on the test backend.
struct Chat {
    port: u16,
    session: String,
    conv: String,
}

impl Chat {
    fn open(port: u16, conv: &str) -> R<Chat> {
        let identity = json!({"conv_id": conv, "agent_id": conv, "run_id": format!("data-live-{conv}")});
        let init = json!({"jsonrpc": "2.0", "id": RPC_ID.fetch_add(1, Ordering::Relaxed), "method": "initialize",
            "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "data-live", "version": "1"}}});
        let (answer, http) = rpc(port, None, Some(&identity), &init, CALL)?;
        let session = http.1.iter().find(|(k, _)| k == "mcp-session-id").map(|(_, v)| v.clone()).filter(|s| !s.is_empty());
        let session = session.ok_or_else(|| format!("initialize gave no session: {answer}"))?;
        rpc(port, Some(&session), None, &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}), CALL)?;
        Ok(Chat { port, session, conv: conv.into() })
    }

    fn call(&self, tool: &str, args: Value, limit: Duration) -> R<Value> {
        let msg = json!({"jsonrpc": "2.0", "id": RPC_ID.fetch_add(1, Ordering::Relaxed), "method": "tools/call", "params": {"name": tool, "arguments": args}});
        let out = rpc(self.port, Some(&self.session), None, &msg, limit).and_then(|(answer, _)| tool_answer(tool, &answer));
        // A refusal is printed whole: its cause is often at the end (a compose error after
        // its progress lines).
        eprintln!("data-live: {} {tool} -> {}", self.conv, match &out {
            Ok(v) => v.to_string().chars().take(400).collect::<String>(),
            Err(e) => e.clone(),
        });
        out
    }
}

// ---------------------------------------------------------------- the backend

fn backend_exe() -> Option<PathBuf> {
    std::env::var_os("WALLS_LIVE_BACKEND").map(PathBuf::from).or_else(|| option_env!("CARGO_BIN_EXE_Ducky-Backend").map(PathBuf::from)).filter(|p| p.is_file())
}

/// `exe` with `root`'s own home, app data and temp folders (as `walls_live`'s `DataRoot`).
fn isolated(exe: &Path, root: &Path) -> Command {
    let (home, local, roaming, tmp) = (root.join("home"), root.join("local"), root.join("roaming"), root.join("tmp"));
    let mut cmd = Command::new(exe);
    cmd.env("DUCKY_TESTS_ISOLATED_APPDATA", "1")
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("LOCALAPPDATA", &local)
        .env("APPDATA", &roaming)
        .env("XDG_DATA_HOME", &local)
        .env("XDG_CONFIG_HOME", &roaming)
        .env("XDG_CACHE_HOME", tmp.join("cache"))
        .env("TMP", &tmp)
        .env("TEMP", &tmp)
        .env("TMPDIR", &tmp)
        .current_dir(root);
    if let Some(shared) = shared_data() {
        cmd.env("LOCALAPPDATA", &shared).env("XDG_DATA_HOME", &shared);
    }
    cmd
}

fn app_data(root: &Path) -> PathBuf {
    shared_data().unwrap_or_else(|| root.join("local")).join("UEFN-Ducky")
}

/// The test backend; dropping it closes its stdin (its normal stop), then kills what is left.
struct Backend {
    child: Child,
    stdin: Option<ChildStdin>,
    port: u16,
}

impl Backend {
    fn start(root: &Path) -> R<Backend> {
        let exe = backend_exe().ok_or("no backend binary: run through `cargo test -p backend` or set WALLS_LIVE_BACKEND")?;
        for d in ["home", "local", "roaming", "tmp/cache"] {
            std::fs::create_dir_all(root.join(d)).map_err(|e| e.to_string())?;
        }
        let mut cmd = isolated(&exe, root);
        cmd.args(["--port", "0"]).env("DUCKY_MCP_PUBLISH", "off").env("DUCKY_WORKFLOW_SCHEDULER", "off");
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit());
        let mut child = cmd.spawn().map_err(|e| format!("start {}: {e}", exe.display()))?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let mut backend = Backend { child, stdin, port: 0 };
        let stdout = stdout.ok_or("the backend has no stdout")?;
        let (tx, rx) = mpsc::channel();
        // Keeps reading after the hello, so the backend never blocks on a full pipe.
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let _ = tx.send(line);
            }
        });
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let line = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())).map_err(|_| "the backend said no hello within 60 s".to_string())?;
            let Ok(hello) = serde_json::from_str::<Value>(&line) else { continue };
            if hello["t"] == "hello" {
                backend.port = hello["port"].as_u64().and_then(|p| u16::try_from(p).ok()).filter(|p| *p > 0).ok_or(format!("hello without a port: {line}"))?;
                remember_mcp_token(backend.port, &hello);
                return Ok(backend);
            }
        }
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Backend {
    /// Its normal stop: stdin closes, then whatever is left is killed.
    fn stop(&mut self) {
        drop(self.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline && matches!(self.child.try_wait(), Ok(None)) {
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Runs `cmd` to its end or kills it at `limit`; its output when it succeeded.
fn run_limited(mut cmd: Command, limit: Duration) -> R<String> {
    let log = std::env::temp_dir().join(format!("ducky-data-cli-{}-{}.log", std::process::id(), RPC_ID.fetch_add(1, Ordering::Relaxed)));
    let file = std::fs::File::create(&log).map_err(|e| e.to_string())?;
    let mut child = cmd.stdout(file.try_clone().map_err(|e| e.to_string())?).stderr(file).spawn().map_err(|e| e.to_string())?;
    let deadline = Instant::now() + limit;
    let status = loop {
        match child.try_wait().map_err(|e| e.to_string())? {
            Some(status) => break Some(status),
            None if Instant::now() >= deadline => break None,
            None => std::thread::sleep(Duration::from_millis(200)),
        }
    };
    let out = std::fs::read_to_string(&log).unwrap_or_default();
    let _ = std::fs::remove_file(&log);
    match status {
        Some(s) if s.success() => Ok(out),
        Some(s) => Err(format!("exit {s}: {out}")),
        None => {
            let _ = child.kill();
            let _ = child.wait();
            Err(format!("still running after {limit:?}: {out}"))
        }
    }
}

// ---------------------------------------------------------------- the live store

/// A sandbox stack name (`^[a-z0-9][a-z0-9-]{0,30}$`) for `store`, unique to the run.
pub fn stack_name(ns: &str, store: &str) -> String {
    let tail: String = ns.rsplit('-').next().unwrap_or_default().chars().rev().take(6).collect::<Vec<_>>().into_iter().rev().collect();
    let store: String = store.to_ascii_lowercase().chars().map(|c| if c.is_ascii_lowercase() || c.is_ascii_digit() { c } else { '-' }).collect();
    let mut name = format!("fx{tail}-{store}");
    name.truncate(31);
    name.trim_end_matches('-').to_string()
}

/// The fixture's compose.yaml for one stack: its name, port and pinned images filled in; the
/// seed service kept (first start) or cut (every later start, so a lost volume stays empty).
pub fn render(compose: &str, stack: &str, port: u16, lock: &Value, platform: &str, seed: bool) -> R<String> {
    let mut out = compose.replace("\r\n", "\n");
    if seed {
        out = out.replace("    profiles: [\"seed\"]\n", "");
    } else {
        let start = out.find("\n  seed:\n").ok_or("compose.yaml has no seed service")?;
        let end = out[start..].find("\nnetworks:\n").map(|i| start + i).ok_or("compose.yaml has no networks after its seed service")?;
        out.replace_range(start..end, "");
    }
    out = out.replace("${SEED_FILE:-/seed/orders.json}", "/seed/orders.json").replace("${DUCKY_FIXTURE_NS:?}", stack).replace("${DUCKY_FIXTURE_PORT:?}", &port.to_string());
    for var in image_vars(&out) {
        let image = pinned(lock, &var, Some(platform)).ok_or_else(|| format!("{var} is not in the lock for {platform}"))?;
        out = out.replace(&format!("${{{var}:?}}"), &image);
    }
    check(!out.contains("${"), format!("compose.yaml still has a variable: {out}"))?;
    Ok(out)
}

struct Stack {
    name: String,
    port: u16,
    seeded: bool,
}

/// A store planted in another made-up chat: its session, stack and seeded hash.
struct Foreign {
    chat: Chat,
    port: u16,
    hash: String,
}

/// Ducky's own store, driven as an agent and the Sandbox tab drive it. Drop clears only its
/// chats' sandboxes and removes only their volumes, then the backend stops and the run's
/// folder goes.
pub struct Live {
    // Field order is drop order: the chats' cleanup runs in Drop, the backend stops before
    // the run's folder is removed.
    chat: Chat,
    foreign: BTreeMap<String, Foreign>,
    backend: Backend,
    run: Run,
    root: PathBuf,
    work: PathBuf,
    stacks: BTreeMap<String, Stack>,
    pending: BTreeMap<String, Vec<Value>>,
    active: String,
    lock: Value,
    platform: &'static str,
    untested: Untested,
    /// Each store's volume id once the Volumes page listed it: a removed VM forgets the record,
    /// and its backups are still asked for by that id.
    seen: std::cell::RefCell<BTreeMap<String, String>>,
    /// The VM was removed: the next restore sets it up again first, as a person's next click does.
    removed: bool,
    /// Each attach target's own stack (`who` -> an unseeded fixture stack): its `db` gets the attach.
    peers: BTreeMap<String, Stack>,
    /// The read-write attaches now: while any is there the store's own `db` (its writer) is stopped.
    writing: std::collections::BTreeSet<String>,
}

/// Where an attached store appears in the target's `db`.
const ATTACH_PATH: &str = "/mnt/attached";

/// A port nothing listens on now, never one this process handed out before: the cases run side
/// by side, and the OS gives a just-freed port out again, so two stacks got the same one.
fn free_port() -> R<u16> {
    static GIVEN: std::sync::Mutex<std::collections::BTreeSet<u16>> = std::sync::Mutex::new(std::collections::BTreeSet::new());
    // Above 61000: the stack's port is bound inside the Linux VM, whose own outgoing
    // connections take ports up to 60999; one of those made `up` fail "address already in use".
    for _ in 0..256 {
        let any = std::net::TcpListener::bind("127.0.0.1:0").and_then(|l| l.local_addr()).map(|a| a.port()).map_err(|e| e.to_string())?;
        let port = 61000 + any % 4500;
        if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() && GIVEN.lock().unwrap_or_else(|p| p.into_inner()).insert(port) {
            return Ok(port);
        }
    }
    Err("no loopback port this run hasn't handed out already".into())
}

fn open_sandbox(chat: &Chat) -> R<PathBuf> {
    let open = chat.call("sandbox_open", json!({}), UP)?;
    open["work"].as_str().map(PathBuf::from).ok_or_else(|| format!("sandbox_open named no work folder: {open}"))
}

fn copy_file(from: &Path, to: &Path) -> R<()> {
    std::fs::create_dir_all(to.parent().unwrap()).map_err(|e| e.to_string())?;
    std::fs::copy(from, to).map(|_| ()).map_err(|e| format!("{}: {e}", from.display()))
}

/// Every string under `keys` anywhere in `v`.
fn strings_at(v: &Value, keys: &[&str], out: &mut Vec<String>) {
    match v {
        Value::Object(m) => {
            for (k, x) in m {
                if let Some(s) = x.as_str().filter(|_| keys.contains(&k.as_str())) {
                    out.push(s.to_string());
                }
                strings_at(x, keys, out);
            }
        }
        Value::Array(a) => a.iter().for_each(|x| strings_at(x, keys, out)),
        _ => {}
    }
}

impl Live {
    fn start(untested: Untested) -> R<Live> {
        let platform = native_platform().ok_or("no Linux image platform on this PC")?;
        let run = Run::new();
        let root = run.root.join("ducky");
        let backend = Backend::start(&root)?;
        let chat = Chat::open(backend.port, &format!("{}-main", run.ns))?;
        // Nobody answers an Allow card here: without this a stack waits on its card.
        allow_everything(backend.port, &app_data(&root), &chat.conv)?;
        let work = open_sandbox(&chat)?;
        Ok(Live {
            chat,
            foreign: BTreeMap::new(),
            backend,
            run,
            root,
            work,
            stacks: BTreeMap::new(),
            pending: BTreeMap::new(),
            active: MAIN.into(),
            lock: lock(),
            platform,
            untested,
            seen: Default::default(),
            removed: false,
            peers: BTreeMap::new(),
            writing: Default::default(),
        })
    }

    /// `who`'s target stack: a fixture stack of its own with no seed, started once.
    fn peer(&mut self, who: &str) -> R<String> {
        if let Some(p) = self.peers.get(who) {
            return Ok(p.name.clone());
        }
        let st = Stack { name: stack_name(&self.run.ns, &format!("at-{who}")), port: free_port()?, seeded: true };
        let file = self.write_stack(&self.work, &st.name, st.port, None)?;
        self.up(&self.chat, &st.name, &file)?;
        ready(st.port, None)?;
        let name = st.name.clone();
        self.peers.insert(who.into(), st);
        Ok(name)
    }

    /// A start or stop of one stack's `db` (the Sandbox tab's service button), settled.
    fn db_action(&self, stack: &str, action: &str) -> R<()> {
        let answer = self.panel("sandbox_service_action", json!({"service": "db", "project": stack, "action": action, "chat_id": self.chat.conv}))?;
        self.settled(&answer, &format!("{action} {stack}/db"))
    }

    fn attach_call(&self, volume: &str, peer: &str, rw: bool) -> R<Value> {
        let args = json!({"volume": volume, "target": format!("{peer}/db"), "mode": if rw { "rw" } else { "ro" }, "path": ATTACH_PATH});
        self.tool(&self.chat, "sandbox_volume_attach", args, UP)
    }

    /// Whether Ducky has an engine, asked once before the first engine call (see [`engine_gate`]).
    fn engine(&self) -> R<Option<String>> {
        // This run's backend brings the VM up itself, as the Sandbox tab's click does: a fresh
        // root has none, so every live case read "not installed" without it.
        if let Err(why) = vm_up_once(|| panel_call(self.backend.port, &app_data(&self.root), "sandbox_vm_start", &json!({}), UP)) {
            if engine_required() {
                return Err(format!("{REQUIRE_ENGINE} is set and {why}"));
            }
            return Ok(Some(why));
        }
        engine_gate(engine_required(), || self.chat.call("sandbox_open", json!({}), STATUS), UP)
    }

    /// Records an untested call, so a case that expected a refusal there still fails.
    fn mark<T>(&self, out: R<T>) -> R<T> {
        if let Err(e) = &out {
            if e.starts_with("untested:") {
                self.untested.lock().unwrap_or_else(|p| p.into_inner()).push(e.clone());
            }
        }
        out
    }

    fn need(&self, key: &str) -> R<Call> {
        self.mark(need(key))
    }

    /// A method whose row is mapped but has no adapter here (a `Missing` row never gets past `need`).
    fn unmapped(&self, key: &str) -> R<()> {
        let call = self.need(key)?;
        self.mark(Err(format!("untested: {key}: {call:?} has no adapter in data.rs yet")))
    }

    /// A `sandbox_stack_up` answered `busy` is called again, as an agent is told ([`crate::busy`]).
    fn tool(&self, chat: &Chat, name: &str, args: Value, limit: Duration) -> R<Value> {
        let out = if name == "sandbox_stack_up" {
            crate::busy::again_while_busy(|| chat.call(name, args.clone(), limit), |out| out.as_ref().err().is_some_and(|why| crate::busy::says_busy(why)))
        } else {
            chat.call(name, args, limit)
        };
        self.mark(out)
    }

    fn panel(&self, method: &str, args: Value) -> R<Value> {
        let mut headers = vec![("Content-Type", "application/json".to_string())];
        if let Some(secret) = std::fs::read_to_string(app_data(&self.root).join("run").join("local_secret")).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
            headers.push(("x-ducky-local-secret", secret));
        }
        let out = http(self.backend.port, "POST", &format!("/__panel_api/{method}"), &headers, &json!({"args": args}).to_string(), UP).and_then(|(status, _, body)| panel_answer(method, status, &body));
        eprintln!("data-live: panel {method} -> {}", match &out {
            Ok(v) => v.to_string().chars().take(400).collect::<String>(),
            Err(e) => e.clone(),
        });
        self.mark(out)
    }

    fn stack(&self, store: &str) -> R<&Stack> {
        self.stacks.get(store).ok_or_else(|| format!("no store {store} in this run"))
    }

    fn add_stack(&mut self, store: &str) -> R<()> {
        if !self.stacks.contains_key(store) {
            let stack = Stack { name: stack_name(&self.run.ns, store), port: free_port()?, seeded: false };
            self.stacks.insert(store.into(), stack);
        }
        Ok(())
    }

    /// Writes a stack's files into `work` and gives back its compose file inside the sandbox.
    fn write_stack(&self, work: &Path, name: &str, port: u16, seed: Option<&[Value]>) -> R<String> {
        let dir = work.join(name);
        for rel in ["db/db.py", "api/app.py", "web/default.conf"] {
            copy_file(&super::support::dir().join(rel), &dir.join(rel))?;
        }
        std::fs::create_dir_all(dir.join("seed")).map_err(|e| e.to_string())?;
        if let Some(rows) = seed {
            std::fs::write(dir.join("seed/orders.json"), Value::from(rows.to_vec()).to_string()).map_err(|e| e.to_string())?;
        }
        std::fs::write(dir.join("compose.yaml"), render(&read("compose.yaml"), name, port, &self.lock, self.platform, seed.is_some())?).map_err(|e| e.to_string())?;
        Ok(sandbox_rel(work, &format!("{name}/compose.yaml")))
    }

    /// `sandbox_stack_up` twice: check the file, then start the checked revision.
    fn up(&self, chat: &Chat, name: &str, file: &str) -> R<()> {
        let checked = self.tool(chat, "sandbox_stack_up", json!({"file": file, "name": name}), CALL)?;
        let revision = checked["revision"].as_str().ok_or_else(|| format!("sandbox_stack_up gave no revision: {checked}"))?.to_string();
        let started = self.tool(chat, "sandbox_stack_up", json!({"file": file, "name": name, "revision": revision}), UP).map(|_| ());
        if started.is_err() {
            // A refused up can leave the containers compose already made, and they hold the
            // stack's volume: taken down here, so the case's clean-up can remove it. The
            // refusal is still the case's failure.
            let _ = self.tool(chat, "sandbox_stack_down", json!({"name": name}), UP);
        }
        started
    }

    /// Brings `store`'s stack up again without its seed service.
    fn restart(&self, store: &str) -> R<()> {
        let st = self.stack(store)?;
        let file = self.write_stack(&self.work, &st.name, st.port, None)?;
        self.up(&self.chat, &st.name, &file)?;
        ready(st.port, None).map(|_| ())
    }

    /// The Volumes page. It only reads, so a load the backend cut at its 30 s (HTTP 504: the
    /// engine looked at slowly, as in the one-CPU Mac test VM) is loaded again, as a person would.
    fn volumes(&self) -> R<Value> {
        let mut out = self.panel("sandbox_volumes", json!({}));
        for _ in 0..3 {
            if !out.as_ref().err().is_some_and(|why| why.contains("HTTP 504")) {
                break;
            }
            out = self.panel("sandbox_volumes", json!({}));
        }
        out
    }

    /// This run's volume entries owned by `conv`, with the page's generation.
    fn owned_volumes(&self, conv: &str) -> R<(Value, Vec<Value>)> {
        let page = self.volumes()?;
        let mine = page["volumes"].as_array().into_iter().flatten().filter(|v| v["owner"]["conv_id"] == conv).cloned().collect();
        Ok((page["generation"].clone(), mine))
    }

    fn volume_of(&self, store: &str) -> R<(Value, Value)> {
        let name = stack_name(&self.run.ns, store);
        let (generation, mine) = self.owned_volumes(&self.chat.conv)?;
        let v = mine.into_iter().find(|v| v["owner"]["project"] == name.as_str()).ok_or_else(|| format!("{store} has no volume of this run"))?;
        Ok((generation, v))
    }

    fn store_of(&self, project: &str) -> String {
        self.stacks.iter().find(|(_, s)| s.name == project).map(|(k, _)| k.clone()).unwrap_or_else(|| project.to_string())
    }

    /// The compose project Ducky runs `stack` of this run's chat as (`stacks::project_name`):
    /// what the Compose page's services and a service's row name as their project.
    fn compose_project(&self, stack: &str) -> String {
        let hash: String = Sha256::digest(self.chat.conv.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
        format!("ducky-{}-{stack}", &hash[..8])
    }

    /// `store`'s data volume as the Volumes page lists it: what `sandbox_backup(row_id)` and
    /// `sandbox_backups(row_id)` take (a volume's engine id, never a container's row).
    fn volume_row(&self, store: &str) -> R<String> {
        let listed = self.volume_of(store).and_then(|(_, v)| v["id"].as_str().map(String::from).ok_or_else(|| format!("{store}: its volume has no id: {v}")));
        match listed {
            Ok(id) => {
                self.seen.borrow_mut().insert(store.into(), id.clone());
                Ok(id)
            }
            Err(why) => self.seen.borrow().get(store).cloned().ok_or(why),
        }
    }

    /// `sandbox_storage_preview` once Ducky has measured the VM's storage: before the first
    /// measurement ends it answers an empty preview with no id (at most [`PREVIEW_WAIT`]). A
    /// later answer may say `stale` while a newer measurement runs; its id is still one apply
    /// takes, so it is used.
    fn measured_preview(&self) -> R<Value> {
        let deadline = Instant::now() + PREVIEW_WAIT;
        loop {
            let preview = self.panel("sandbox_storage_preview", json!({}))?;
            if preview["preview"]["preview_id"].as_str().is_some_and(|id| !id.is_empty()) {
                return Ok(preview);
            }
            if Instant::now() >= deadline {
                return Err(format!("sandbox_storage_preview still measuring after {} s: {preview}", PREVIEW_WAIT.as_secs()));
            }
            std::thread::sleep(Duration::from_secs(5));
        }
    }

    /// Waits for a panel answer's job to end (`job` or the answer itself; no state: it ended
    /// inside the call). Ok only when it ended `done`.
    fn settled(&self, answer: &Value, what: &str) -> R<()> {
        let mut job = if answer["job"].is_object() { answer["job"].clone() } else { answer.clone() };
        let id = job["id"].as_str().map(String::from).or_else(|| job["id"].as_u64().map(|n| n.to_string())).or_else(|| answer["job_id"].as_u64().map(|n| n.to_string()));
        let deadline = Instant::now() + UP;
        loop {
            match job["state"].as_str().unwrap_or("done") {
                "done" | "succeeded" => return Ok(()),
                state @ ("failed" | "cancelled") => return Err(format!("{what}: the job ended {state}: {}", job["error"].as_str().unwrap_or_default())),
                _ if Instant::now() >= deadline => return Err(format!("{what}: the job didn't end within {} s: {job}", UP.as_secs())),
                _ => std::thread::sleep(Duration::from_secs(2)),
            }
            let id = id.clone().ok_or_else(|| format!("{what}: a running job with no id: {answer}"))?;
            job = self.panel("sandbox_job", json!({"job_id": id}))?["job"].clone();
        }
    }
}

/// `GET /api/ready` until it answers (with `want`'s data hash, when given); its data hash.
fn ready(port: u16, want: Option<&str>) -> R<String> {
    let deadline = Instant::now() + READY;
    let mut last = String::new();
    while Instant::now() < deadline {
        match http(port, "GET", "/api/ready", &[], "", Duration::from_secs(10)) {
            Ok((200, _, body)) => {
                let data = serde_json::from_str::<Value>(&body).ok().and_then(|v| v["data"].as_str().map(String::from)).unwrap_or_default();
                if want.is_none_or(|w| w == data) && !data.is_empty() {
                    return Ok(data);
                }
                last = body;
            }
            Ok((status, _, body)) => last = format!("HTTP {status} {body}"),
            Err(e) => last = e,
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    Err(format!("127.0.0.1:{port}/api/ready not ready in {READY:?}: {last}"))
}

impl Store for Live {
    fn insert(&mut self, store: &str, row: &Value) -> R<()> {
        self.need("insert")?;
        self.add_stack(store)?;
        let rows = self.pending.entry(store.into()).or_default();
        rows.retain(|r| r["id"] != row["id"]);
        rows.push(row.clone());
        Ok(())
    }

    fn checkpoint(&mut self, store: &str) -> R<()> {
        self.need("checkpoint")?;
        let (name, port, seeded) = {
            let st = self.stack(store)?;
            (st.name.clone(), st.port, st.seeded)
        };
        if seeded {
            return ready(port, None).map(|_| ());
        }
        let rows = self.pending.get(store).cloned().unwrap_or_default();
        let file = self.write_stack(&self.work, &name, port, Some(&rows))?;
        self.up(&self.chat, &name, &file)?;
        ready(port, Some(&data_hash(&rows)))?;
        // Every later start runs without the seed: a volume that lost its rows stays empty.
        self.write_stack(&self.work, &name, port, None)?;
        if let Some(st) = self.stacks.get_mut(store) {
            st.seeded = true;
        }
        Ok(())
    }

    fn read(&self, store: &str, id: i64) -> R<Option<String>> {
        self.need("read")?;
        match http(self.stack(store)?.port, "GET", &format!("/api/orders/{id}"), &[], "", Duration::from_secs(10))? {
            (200, _, body) => Ok(Some(body.trim().to_string())),
            (404 | 503, _, _) => Ok(None),
            (status, _, body) => Err(format!("{store}: /api/orders/{id}: HTTP {status} {body}")),
        }
    }

    fn hash(&self, store: &str) -> R<String> {
        self.need("hash")?;
        ready(self.stack(store)?.port, None)
    }

    fn stores(&self) -> R<Vec<String>> {
        self.need("stores")?;
        let (_, mine) = self.owned_volumes(&self.chat.conv)?;
        let mut out: Vec<String> = mine.iter().filter_map(|v| v["owner"]["project"].as_str()).map(|p| self.store_of(p)).collect();
        out.sort();
        out.dedup();
        Ok(out)
    }

    fn life(&mut self, store: &str, step: Life) -> R<()> {
        self.need(life_key(step))?;
        let name = self.stack(store)?.name.clone();
        match step {
            Life::StopStart => {
                // Each job ends before the next step: a start still queued when the case goes
                // on brings `db` back after the case's own clear.
                for action in ["stop", "start"] {
                    let answer = self.panel("sandbox_service_action", json!({"service": "db", "project": name, "action": action, "chat_id": self.chat.conv}))?;
                    self.settled(&answer, &format!("{action} db"))?;
                }
                ready(self.stack(store)?.port, None).map(|_| ())
            }
            Life::DownUp => {
                self.tool(&self.chat, "sandbox_stack_down", json!({"name": name}), UP)?;
                self.restart(store)
            }
            Life::Remove => {
                // Remove finds the service's row by its compose project: this chat runs several
                // stacks with the same service names.
                let project = self.compose_project(&name);
                for service in ["web", "api", "db"] {
                    self.panel("sandbox_service_action", json!({"service": service, "project": project, "action": "remove", "chat_id": self.chat.conv}))?;
                }
                self.restart(store)
            }
            Life::Clear => {
                self.tool(&self.chat, "sandbox_clear", json!({}), Duration::from_secs(300))?;
                self.work = open_sandbox(&self.chat)?;
                let seeded: Vec<String> = self.stacks.iter().filter(|(_, s)| s.seeded).map(|(k, _)| k.clone()).collect();
                for s in seeded {
                    self.restart(&s)?;
                }
                Ok(())
            }
        }
    }

    /// A backup as a person makes one: the product refuses a volume with a running writer, so
    /// `db` is stopped first (its own service stop), the backup job must end `done`, and `db`
    /// starts again for the rest of the case.
    fn backup(&mut self, store: &str, protect: bool) -> R<String> {
        self.need("backup")?;
        let row = self.volume_row(store)?;
        let name = self.stack(store)?.name.clone();
        let db = |action: &str| json!({"service": "db", "project": name, "action": action, "chat_id": self.chat.conv});
        let stopped = self.panel("sandbox_service_action", db("stop"))?;
        self.settled(&stopped, "stop db")?;
        // The stop's job can read ended before its container is down: the backup's own check
        // decides, asked again while it still sees the writer (bounded; it is never skipped).
        let deadline = Instant::now() + READY;
        let made = loop {
            let made = self.panel("sandbox_backup", json!({"row_id": row, "label": if protect { "protected" } else { "" }})).and_then(|made| self.settled(&made, "sandbox_backup").map(|_| made));
            match made {
                Err(why) if why.contains("stop the writers first") && Instant::now() < deadline => std::thread::sleep(Duration::from_secs(5)),
                made => break made,
            }
        };
        let id = made.and_then(|made| {
            let id = made["job"]["id"].as_str().or_else(|| made["backup_id"].as_str()).or_else(|| made["id"].as_str()).or_else(|| made["backup"]["id"].as_str());
            id.map(String::from).ok_or_else(|| format!("sandbox_backup named no backup: {made}"))
        });
        // `db` comes back whatever the backup said, so the case's next reads find it.
        let started = self.panel("sandbox_service_action", db("start")).and_then(|s| self.settled(&s, "start db"));
        let id = id?;
        started?;
        ready(self.stack(store)?.port, None)?;
        Ok(id)
    }


    fn backups(&self) -> R<Vec<String>> {
        self.need("backups")?;
        let row = self.volume_row(MAIN)?;
        let page = self.panel("sandbox_backups", json!({"row_id": row, "chat_id": self.chat.conv}))?;
        // The page's list is `items` (`backups` kept for an older answer).
        let list = page["items"].as_array().or_else(|| page["backups"].as_array()).ok_or_else(|| format!("sandbox_backups listed no backups: {page}"))?;
        // Every listed backup must still read back against its manifest.
        if let Some(bad) = list.iter().find(|b| b["verified"] == false) {
            return Err(format!("a listed backup no longer verifies: {bad}"));
        }
        Ok(list.iter().filter_map(|b| b["id"].as_str().or_else(|| b["backup_id"].as_str())).map(String::from).collect())
    }

    fn corrupt(&mut self, backup: &str) -> R<()> {
        self.need("corrupt")?;
        // Only this chat's own archive in Ducky's backups folder. On a shared data root other
        // chats' backups sit beside it, and an id is `data-<seconds>`: two chats backed up in
        // the same second share it, and a search by name corrupted the other case's archive.
        let path = app_data(&self.root).join("sandbox-backups").join(&self.chat.conv).join(format!("{backup}.tar"));
        let path = self.mark(Some(path).filter(|p| p.is_file()).ok_or_else(|| format!("untested: corrupt: no archive {backup}.tar in this chat's backups folder")))?;
        let mut bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
        let middle = bytes.len() / 2;
        let byte = bytes.get_mut(middle).ok_or_else(|| format!("{} is empty", path.display()))?;
        *byte ^= 0xff;
        std::fs::write(&path, bytes).map_err(|e| e.to_string())
    }

    fn restore(&mut self, backup: &str, into: &str) -> R<()> {
        self.need("restore")?;
        self.add_stack(into)?;
        let (target, port) = {
            let st = self.stack(into)?;
            (st.name.clone(), st.port)
        };
        let after_removal = self.removed;
        if self.removed {
            // The same running backend sets the VM up again after another process removed it (no
            // restart). A first set-up answers `setting_up` (or outlasts the panel route's 30 s:
            // 504) until it is done: asked again, bounded.
            let deadline = Instant::now() + UP;
            loop {
                match self.panel("sandbox_vm_start", json!({})) {
                    Err(why) if (why.contains("(setting_up)") || why.contains("HTTP 504")) && Instant::now() < deadline => std::thread::sleep(Duration::from_secs(10)),
                    started => {
                        started?;
                        break;
                    }
                }
            }
            self.removed = false;
            // The uninstall cleared the chat (its box went with it): its sandbox opens again.
            self.work = open_sandbox(&self.chat)?;
        }
        // As the Sandbox tab sends it: no chat, so the page's generation and the restore's check
        // sum the same chats (a shared data folder lists other chats' kept volumes too). Right
        // after a VM removal the page lists nothing and the backup is found through the asking chat.
        let chat = if after_removal { self.chat.conv.as_str() } else { "" };
        // As the page does when another chat changed the volumes since it loaded (cases running
        // beside this one on the same data folder): read it again and restore with the new one.
        let mut tries = 0;
        let restored = loop {
            let generation = self.volumes()?["generation"].clone();
            match self.panel("sandbox_restore_copy", json!({"backup_id": backup, "target_project": target, "generation": generation, "chat_id": chat})) {
                Err(why) if why.contains("stale_generation") && tries < 5 => tries += 1,
                other => break other?,
            }
        };
        // The answer is ok with the job inside: a refused restore is a failed job.
        self.settled(&restored, "sandbox_restore_copy")?;
        let file = self.write_stack(&self.work, &target, port, None)?;
        self.up(&self.chat, &target, &file)?;
        ready(port, None)?;
        if let Some(st) = self.stacks.get_mut(into) {
            st.seeded = true;
        }
        Ok(())
    }

    fn migrate(&mut self, _store: &str, _fault: Option<Fault>) -> R<()> {
        self.unmapped("migrate")
    }

    fn plant_stale(&mut self, _store: &str) -> R<()> {
        self.unmapped("plant_stale")
    }

    fn recover(&mut self) -> R<()> {
        self.need("recover")?;
        let generation = self.panel("sandbox_recovery", json!({}))?["generation"].clone();
        self.panel("sandbox_recover", json!({"action": "clean_leftovers", "generation": generation})).map(|_| ())
    }

    /// A read-write attach as a person makes one: the product refuses a second writer, so the
    /// store's own `db` is stopped first (and stays stopped while a writer is attached).
    fn attach(&mut self, store: &str, who: &str) -> R<()> {
        self.need("attach")?;
        let rw = !who.starts_with("reader");
        let peer = self.peer(who)?;
        let volume = self.volume_row(store)?;
        let own = self.stack(store)?.name.clone();
        let stopped_here = rw && self.writing.is_empty();
        if stopped_here {
            self.db_action(&own, "stop")?;
        }
        // The stop's job can read ended before its container is down: asked again while the
        // product still sees that writer (bounded), only for the first writer.
        let deadline = Instant::now() + READY;
        let out = loop {
            match self.attach_call(&volume, &peer, rw) {
                Err(why) if stopped_here && why.contains("stop the writers first") && Instant::now() < deadline => std::thread::sleep(Duration::from_secs(5)),
                out => break out,
            }
        };
        match out {
            Ok(_) => {
                if rw {
                    self.writing.insert(who.into());
                }
                Ok(())
            }
            Err(why) => {
                if stopped_here {
                    let _ = self.db_action(&own, "start");
                }
                Err(why)
            }
        }
    }

    fn detach(&mut self, store: &str, who: &str) -> R<()> {
        self.need("detach")?;
        let Some(peer) = self.peers.get(who).map(|p| p.name.clone()) else { return Ok(()) };
        let volume = self.volume_row(store)?;
        self.tool(&self.chat, "sandbox_volume_detach", json!({"volume": volume, "target": format!("{peer}/db")}), UP)?;
        if self.writing.remove(who) && self.writing.is_empty() {
            let own = self.stack(store)?.name.clone();
            self.db_action(&own, "start")?;
            ready(self.stack(store)?.port, None)?;
        }
        Ok(())
    }

    /// The first read updates the target's stack (`sandbox_stack_up` again) so its `db` reads
    /// the attached store's file; the update keeps the attach. Later reads change nothing. Its
    /// app answers the rows hash.
    fn read_attached(&self, store: &str, who: &str) -> R<String> {
        self.need("read_attached")?;
        self.stack(store)?;
        let peer = self.peers.get(who).ok_or_else(|| format!("{who} has no target stack: attach first"))?;
        let path = self.work.join(&peer.name).join("compose.yaml");
        if std::fs::read_to_string(&path).is_ok_and(|t| t.contains("DB_PATH")) {
            return ready(peer.port, None);
        }
        let file = self.write_stack(&self.work, &peer.name, peer.port, None)?;
        let text = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
        let db_command = "    command: [\"/app/db.py\"]\n";
        check(text.contains(db_command), "compose.yaml's db has no command line to add DB_PATH under")?;
        let reads = text.replacen(db_command, &format!("{db_command}    environment:\n      DB_PATH: {ATTACH_PATH}/orders.db\n"), 1);
        std::fs::write(&path, reads).map_err(|e| e.to_string())?;
        self.up(&self.chat, &peer.name, &file)?;
        ready(peer.port, None)
    }

    fn restart_target(&mut self, who: &str) -> R<()> {
        self.need("restart_target")?;
        let peer = self.peers.get(who).map(|p| (p.name.clone(), p.port)).ok_or_else(|| format!("{who} has no target stack: attach first"))?;
        self.db_action(&peer.0, "stop")?;
        self.db_action(&peer.0, "start")?;
        ready(peer.1, None).map(|_| ())
    }

    fn confirm(&self, _store: &str) -> R<String> {
        self.need("confirm")?;
        Ok(self.volumes()?["generation"].to_string())
    }

    fn delete(&mut self, store: &str, confirm: &str) -> R<()> {
        self.need("delete")?;
        let generation: u64 = confirm.trim().parse().map_err(|_| format!("'{confirm}' is not a confirmation; nothing was deleted"))?;
        // Only this run's own volumes: a similarly named one in another chat is never asked for.
        let (current, v) = self.volume_of(store)?;
        let mut generation = generation;
        // A confirmation that was current when this was called: the case's own, not a stale one.
        let was_current = current.as_u64() == Some(generation);
        if store != self.active {
            // The app stops a copy before deleting it; the active store keeps running, so the
            // product must refuse it as in use.
            let name = self.stack(store)?.name.clone();
            self.tool(&self.chat, "sandbox_stack_down", json!({"name": name}), UP)?;
            // The stop itself moves the page's generation: a confirmation that was current
            // before it is current after it; a stale one stays stale.
            if current.as_u64() == Some(generation) {
                generation = self.volumes()?["generation"].as_u64().unwrap_or(generation);
            }
        }
        // As the page does when another chat changed the volumes since it loaded (cases running
        // beside this one on the same data folder): read it again and ask again. Only for a
        // confirmation that was current; a stale or wrong one is sent once, as given.
        let mut tries = 0;
        let removed = loop {
            match self.panel("sandbox_volume_remove", json!({"volume_id": v["id"], "identity": v["identity"], "generation": generation})) {
                Err(why) if was_current && why.contains("stale_generation") && tries < 5 => {
                    tries += 1;
                    generation = self.volumes()?["generation"].as_u64().unwrap_or(generation);
                }
                other => break other.map(|_| ()),
            }
        };
        // Refused: the store this took down comes back, so the case reads it on.
        if removed.is_err() && store != self.active {
            self.restart(store)?;
        }
        removed
    }

    fn plant_foreign(&mut self, name: &str) -> R<()> {
        self.need("plant_foreign")?;
        let stack = stack_name(&self.run.ns, name);
        let chat = Chat::open(self.backend.port, &format!("{}-foreign-{stack}", self.run.ns))?;
        allow_everything(self.backend.port, &app_data(&self.root), &chat.conv)?;
        let work = open_sandbox(&chat)?;
        let port = free_port()?;
        let rows = seed_rows();
        let file = self.write_stack(&work, &stack, port, Some(&rows))?;
        self.foreign.insert(name.into(), Foreign { chat, port, hash: data_hash(&rows) });
        let f = &self.foreign[name];
        self.up(&f.chat, &stack, &file)?;
        ready(port, Some(&f.hash)).map(|_| ())
    }

    fn foreign_intact(&self, name: &str) -> R<bool> {
        self.need("foreign_intact")?;
        let f = self.foreign.get(name).ok_or_else(|| format!("no foreign store {name}"))?;
        let (_, theirs) = self.owned_volumes(&f.chat.conv)?;
        let data = ready(f.port, None).unwrap_or_default();
        Ok(!theirs.is_empty() && data == f.hash)
    }

    fn prune(&mut self, keep: usize) -> R<Vec<String>> {
        self.need("prune")?;
        let before = self.backups()?;
        eprintln!("{RETENTION_UNSUPPORTED}");
        let preview = self.measured_preview()?;
        let mut offered = Vec::new();
        strings_at(&preview, &["id", "backup_id"], &mut offered);
        // ponytail: the preview's own order is taken as oldest first; the newest `keep` stay.
        let mut ids: Vec<String> = offered.into_iter().filter(|id| before.contains(id)).collect();
        ids.truncate(ids.len().saturating_sub(keep));
        self.panel("sandbox_storage_apply", json!({"preview_id": preview["preview"]["preview_id"], "ids": ids}))?;
        let after = self.backups()?;
        Ok(before.into_iter().filter(|b| !after.contains(b)).collect())
    }

    fn cleanup_preview(&mut self) -> R<(Vec<String>, Vec<String>)> {
        self.need("cleanup_preview")?;
        let preview = self.measured_preview()?;
        let items = preview["preview"]["items"].as_array().cloned().unwrap_or_default();
        // Offered: an item with no `protected` reason. Kept: a protected `ducky-vol-<chat>.<project>.<name>`.
        let mut offered: Vec<String> = Vec::new();
        for item in items.iter().filter(|i| i["protected"].is_null()) {
            strings_at(item, &["id", "backup_id", "project", "name", "label"], &mut offered);
        }
        let mut offered: Vec<String> = offered.iter().map(|s| self.store_of(s)).collect();
        let mut kept: Vec<String> = items
            .iter()
            .filter(|i| !i["protected"].is_null())
            .filter_map(|i| i["label"].as_str().filter(|l| l.starts_with("ducky-vol-")).and_then(|l| l.split('.').nth(1)).map(|project| self.store_of(project)))
            .collect();
        for list in [&mut offered, &mut kept] {
            list.sort();
            list.dedup();
        }
        Ok((offered, kept))
    }

    fn uninstall(&mut self) -> R<()> {
        self.need("uninstall")?;
        let names: Vec<String> = self.stacks.values().map(|s| s.name.clone()).collect();
        for name in names {
            self.tool(&self.chat, "sandbox_stack_down", json!({"name": name}), UP)?;
        }
        // A walled chat's box (`DUCKY_SANDBOX_WALLS=vm`) is running work too, and the removal
        // rightly refuses while it runs: a person clears the chat first. Kept volumes stay.
        self.tool(&self.chat, "sandbox_clear", json!({}), Duration::from_secs(300))?;
        let exe = backend_exe().ok_or("no backend binary")?;
        let mut cmd = isolated(&exe, &self.root);
        cmd.arg("--remove-sandbox-vm");
        run_limited(cmd, UP)?;
        self.removed = true;
        Ok(())
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        // Cleanup's own misses are not the case's: only what the scenario hit counts.
        let hit = self.untested.lock().unwrap_or_else(|p| p.into_inner()).clone();
        // Exact ownership: only this run's chats, and only volumes those chats own.
        let convs: Vec<&Chat> = std::iter::once(&self.chat).chain(self.foreign.values().map(|f| &f.chat)).collect();
        // A card this case left open is cancelled first (it would refuse the clear below and
        // meet the next chat on a shared backend), and fails the case at the end.
        let ids: Vec<&str> = convs.iter().map(|c| c.conv.as_str()).collect();
        let left = close_questions(&ids, |method, args| panel_call(self.backend.port, &app_data(&self.root), method, &args, CALL));
        for chat in &convs {
            let _ = chat.call("sandbox_clear", json!({}), Duration::from_secs(300));
        }
        // A case that removed the Linux VM took its volumes with it: nothing is left to remove.
        let volumes = if self.removed { Vec::new() } else { remove_volumes(&ids, |method, args| self.panel(method, args)) };
        let machine = self.remove_own_machine();
        *self.untested.lock().unwrap_or_else(|p| p.into_inner()) = hit;
        fail_if_left(&left);
        fail_if_volumes_left(&volumes);
        if let Some(why) = machine.filter(|_| !std::thread::panicking()) {
            panic!("{why}");
        }
    }
}

impl Live {
    /// The machine this run made in its own folder goes through the product's own removal
    /// (`--remove-sandbox-vm`) while the backend still runs it and the folder that holds its
    /// Podman is there: a stopped machine, or one whose Podman went with the folder, is one the
    /// product rightly refuses. A machine still registered afterwards is the answer, naming it.
    /// A shared `WALLS_LIVE_DATA` VM and the person's own are never touched.
    // ponytail: Windows only (the machine is a WSL distro); add `limactl list -q` with the
    // folder's LIMA_HOME when the live data cases run on a Mac.
    fn remove_own_machine(&self) -> Option<String> {
        let data = app_data(&self.root);
        let person = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
        if !cfg!(windows) || !crate::vm_teardown::owns(&data, shared_data().as_deref(), person.as_deref()) {
            return None;
        }
        let name = std::fs::read_to_string(windows_data(&data).join("machine-name")).ok()?;
        let machine = name.trim();
        let removed = match backend_exe() {
            Some(exe) => {
                let mut cmd = isolated(&exe, &self.root);
                cmd.arg("--remove-sandbox-vm");
                run_limited(cmd, UP).map(|_| ())
            }
            None => Err("no backend binary".into()),
        };
        let distro = format!("podman-{machine}");
        match wsl_distros() {
            Ok(names) if !names.contains(&distro) => None,
            Ok(_) => Some(format!("this run's machine {machine} is still registered after --remove-sandbox-vm: {}", removed.err().unwrap_or_else(|| "it answered ok".into()))),
            Err(why) => Some(format!("can't tell whether this run's machine {machine} is gone: {why}")),
        }
    }
}

/// `wsl -l -q`: every registered distro (WSL writes UTF-16 unless `WSL_UTF8` is set).
fn wsl_distros() -> R<Vec<String>> {
    let out = Command::new("wsl.exe").args(["-l", "-q"]).env_remove("WSL_UTF8").stdin(Stdio::null()).output().map_err(|e| format!("wsl -l -q: {e}"))?;
    if !out.status.success() {
        return Err(format!("wsl -l -q answered {}", out.status));
    }
    Ok(distro_names(&out.stdout))
}

fn distro_names(utf16: &[u8]) -> Vec<String> {
    let wide: Vec<u16> = utf16.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
    String::from_utf16_lossy(&wide).lines().map(|l| l.trim_matches(|c: char| c.is_whitespace() || c == '\0' || c == '\u{feff}').to_string()).filter(|l| !l.is_empty()).collect()
}

#[test]
fn wsl_list_reads_each_distro_once() {
    let text = "\u{feff}Ubuntu-24.04\r\npodman-uefn-ducky-e5102677\r\n\r\n";
    let bytes: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
    assert_eq!(distro_names(&bytes), ["Ubuntu-24.04", "podman-uefn-ducky-e5102677"]);
}

// ---------------------------------------------------------------- running a case

/// Runs `f` on its own thread; a case that hangs fails after `limit` instead of the suite.
pub fn within<T: Send + 'static>(case: &str, limit: Duration, f: impl FnOnce() -> T + Send + 'static) -> R<T> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    // ponytail: a timed-out thread keeps running until it ends; its Run cleans up then.
    match rx.recv_timeout(limit) {
        Ok(out) => Ok(out),
        Err(mpsc::RecvTimeoutError::Timeout) => Err(format!("{case} timed out after {limit:?}")),
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(format!("{case} panicked (its message is above)")),
    }
}

fn run_on(case: &str, store: Box<dyn Store>, scenario: Scenario, limit: Duration) -> R<Notes> {
    within(case, limit, move || {
        let mut store = store;
        let mut notes = Notes::new();
        scenario(&mut *store, &mut notes).map(|_| notes)
    })?
}

/// A live case's verdict: any untested product call fails it, whatever the scenario said.
pub fn verdict(case: &str, out: R<Notes>, untested: &[String]) -> R<Notes> {
    if !untested.is_empty() {
        return Err(format!("{case} untested: {}", untested.join("; ")));
    }
    out.map_err(|e| format!("{case}: {e}"))
}

/// Why the live store isn't there: a missing platform capability is skipped out loud; a
/// store that can't start is a failure ("untested"), never a pass.
pub enum Unavailable {
    Platform(String),
    /// Ducky has no engine on this PC and none is required: unsupported here, said out loud.
    Engine(String),
    Missing(String),
}

/// Ducky's own store for the live run.
pub fn product() -> Result<(Box<dyn Store>, Untested), Unavailable> {
    if native_platform().is_none() {
        return Err(Unavailable::Platform(format!("no Linux image platform for {}", std::env::consts::ARCH)));
    }
    if backend_exe().is_none() {
        return Err(Unavailable::Missing("no backend binary: run through `cargo test -p backend` or set WALLS_LIVE_BACKEND".into()));
    }
    let untested = Untested::default();
    let live = Live::start(untested.clone()).map_err(|why| Unavailable::Missing(format!("the test backend did not open a sandbox: {why}")))?;
    match live.engine() {
        Ok(None) => Ok((Box::new(live), untested)),
        Ok(Some(why)) => Err(Unavailable::Engine(why)),
        Err(why) => Err(Unavailable::Missing(why)),
    }
}

/// Live cases whose subject has no product call in this version: `(case, store method, the
/// panel method it would need)`. They prove the method is absent and say so, never red, never a
/// silent pass; when the product gains the call, the case fails and asks for the real check.
pub const NOT_IN_THIS_VERSION: &[(&str, &str, &str)] = &[
    ("data_full_disk_migration_keeps_the_original", "migrate", "sandbox_migrate"),
    ("data_interrupted_migration_keeps_the_original", "migrate", "sandbox_migrate"),
    ("data_stale_leftover_is_recovered", "plant_stale", "sandbox_migrate"),
];

/// The line such a case prints.
pub fn not_in_this_version_line(case: &str, method: &str) -> String {
    format!("UNSUPPORTED: {case}: the product has no {method} (not in this version)")
}

/// Asks this build's backend for `method` as the Sandbox tab would: an unknown method is the
/// one answer that lets the case say UNSUPPORTED.
fn not_in_this_version(case: &str, key: &str, method: &str) {
    assert!(need(key).is_err_and(|why| why.starts_with("untested:")), "{case}: {key} has a product call now: write its real check");
    if backend_exe().is_none() {
        panic!("{case} untested: no backend binary: run through `cargo test -p backend` or set WALLS_LIVE_BACKEND");
    }
    let live = Live::start(Untested::default()).unwrap_or_else(|why| panic!("{case}: the test backend did not start: {why}"));
    match live.panel(method, json!({})) {
        Err(why) if why.starts_with(&format!("untested: {method} is not a method")) => eprintln!("{}", not_in_this_version_line(case, method)),
        other => panic!("{case}: {method} answered {other:?}: the product has this call now, so this case must check its real behaviour"),
    }
}

/// On a shared data root (`WALLS_LIVE_DATA`) every live case runs on one VM, and a case that
/// removes the VM (`--remove-sandbox-vm`) is rightly refused while the others' work runs on
/// it ("Sandbox work is running (12 running …)", fixtures-x64): it runs alone, the others
/// share the VM.
static ONE_VM: std::sync::RwLock<()> = std::sync::RwLock::new(());
const REMOVES_THE_VM: &[&str] = &["data_uninstall_keeps_protected_backups"];

enum VmShare {
    Alone(#[allow(dead_code)] std::sync::RwLockWriteGuard<'static, ()>),
    Shared(#[allow(dead_code)] std::sync::RwLockReadGuard<'static, ()>),
}

fn vm_share(case: &str) -> VmShare {
    if REMOVES_THE_VM.contains(&case) {
        VmShare::Alone(ONE_VM.write().unwrap_or_else(|p| p.into_inner()))
    } else {
        VmShare::Shared(ONE_VM.read().unwrap_or_else(|p| p.into_inner()))
    }
}

fn live(case: &str, scenario: Scenario) {
    if let Some((_, key, method)) = NOT_IN_THIS_VERSION.iter().find(|(c, ..)| *c == case) {
        return not_in_this_version(case, key, method);
    }
    let _vm = vm_share(case);
    let (store, untested) = match product() {
        Ok(s) => s,
        Err(Unavailable::Platform(why)) => return eprintln!("SKIP {case}: {why}"),
        Err(Unavailable::Engine(why)) => return unsupported(&format!("data::live::{case}"), &why),
        Err(Unavailable::Missing(why)) => panic!("{case} untested: {why}"),
    };
    let out = run_on(case, store, scenario, LIVE_LIMIT);
    let missed = untested.lock().unwrap_or_else(|p| p.into_inner()).clone();
    let mut notes = verdict(case, out, &missed).unwrap_or_else(|e| panic!("{e}"));
    notes.insert("case".into(), case.into());
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("data-records");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(format!("{case}.json")), Value::Object(notes).to_string()).unwrap();
}

/// The plain check: passes on the model, and fails on the model with its bug.
fn model_case(case: &str, scenario: Scenario, bug: Bug) {
    let notes = run_on(case, Box::new(Model::new(None)), scenario, MODEL_LIMIT).unwrap_or_else(|e| panic!("{case}: {e}"));
    assert!(notes.get("hash_before").and_then(Value::as_str).is_some_and(|h| h.starts_with("sha256:")), "{case}: no hash recorded");
    let refused = run_on(case, Box::new(Model::new(Some(bug))), scenario, MODEL_LIMIT);
    assert!(refused.is_err(), "{case}: passed with {bug:?}");
}

macro_rules! cases {
    ($($name:ident => $scenario:path, $bug:expr;)*) => {
        pub const CASES: &[(&str, Scenario, Bug)] = &[$((stringify!($name), $scenario as Scenario, $bug)),*];

        pub mod model {
            use super::*;
            $(#[test] fn $name() { model_case(stringify!($name), $scenario, $bug) })*
        }

        pub mod live {
            use super::*;
            $(#[test] #[ignore = "live S9.22: drives Ducky's own backend and engine"] fn $name() { live(stringify!($name), $scenario) })*
        }
    };
}

cases! {
    data_order_survives_stop_start => stop_start, Bug::StopLosesVolume;
    data_order_survives_down_up => down_up, Bug::DownDropsVolume;
    data_order_survives_container_removal => removal, Bug::RemoveDropsVolume;
    data_sandbox_clear => sandbox_clear, Bug::ClearDropsVolume;
    data_backup_restores_to_a_separate_store_and_switches => restore_and_switch, Bug::RestoreDropsOriginal;
    data_interrupted_migration_keeps_the_original => interrupted_migration, Bug::MigrateInPlace;
    data_full_disk_migration_keeps_the_original => full_disk, Bug::IgnoreDiskSpace;
    data_corrupt_archive_is_refused => corrupt_archive, Bug::SkipVerify;
    data_stale_leftover_is_recovered => stale_state, Bug::KeepStale;
    data_stale_confirmation_is_refused => stale_confirmation, Bug::StaleToken;
    data_concurrent_attach_is_refused => concurrent_attach, Bug::SharedAttach;
    data_attached_volume_reads_the_first_stacks_data => attach_reads, Bug::AttachSeesNothing;
    data_attach_survives_target_stop_start => attach_survives, Bug::RestartDropsAttach;
    data_foreign_fixture_cleanup_is_refused => foreign_cleanup, Bug::CleanupByPrefix;
    data_prune_keeps_protected_backups => retention, Bug::PruneProtected;
    data_cleanup_preview_removes_nothing => cleanup_preview, Bug::PreviewDeletes;
    data_uninstall_keeps_protected_backups => uninstall_keeps_backups, Bug::UninstallDropsBackups;
    data_explicit_delete_removes_only_the_test_copy => explicit_delete, Bug::DeleteAll;
}

// ---------------------------------------------------------------- the harness itself

#[test]
fn the_live_case_that_removes_the_vm_runs_alone() {
    assert!(REMOVES_THE_VM.iter().all(|c| CASES.iter().any(|(name, ..)| name == c)), "{REMOVES_THE_VM:?} are live cases");
    let shared = vm_share("data_sandbox_clear");
    assert!(ONE_VM.try_write().is_err(), "the VM's removal waits for a case on it");
    drop(shared);
    let alone = vm_share("data_uninstall_keeps_protected_backups");
    assert!(ONE_VM.try_read().is_err(), "a case on the VM waits for its removal");
    drop(alone);
}

const ALL_BUGS: &[Bug] = &[
    Bug::StopLosesVolume,
    Bug::DownDropsVolume,
    Bug::RemoveDropsVolume,
    Bug::ClearDropsVolume,
    Bug::RestoreDropsOriginal,
    Bug::MigrateInPlace,
    Bug::IgnoreDiskSpace,
    Bug::SkipVerify,
    Bug::KeepStale,
    Bug::StaleToken,
    Bug::SharedAttach,
    Bug::CleanupByPrefix,
    Bug::PruneProtected,
    Bug::PreviewDeletes,
    Bug::UninstallDropsBackups,
    Bug::DeleteAll,
    Bug::AttachSeesNothing,
    Bug::RestartDropsAttach,
];

#[test]
fn data_cases_are_discovered_and_every_filter_matches() {
    assert!(CASES.len() >= 16, "zero or missing cases: {}", CASES.len());
    let names: std::collections::BTreeSet<_> = CASES.iter().map(|c| c.0).collect();
    assert_eq!(names.len(), CASES.len(), "case names are unique");
    assert!(names.iter().all(|n| n.starts_with("data_")));
    for f in FILTERS {
        let prefix = f.rsplit("::").next().unwrap();
        assert!(names.iter().any(|n| n.starts_with(prefix)), "{f} matches no case");
    }
    for bug in ALL_BUGS {
        assert!(CASES.iter().any(|c| c.2 == *bug), "{bug:?} has no case");
    }
}

#[test]
fn data_a_case_with_no_product_call_says_unsupported() {
    for (case, key, method) in NOT_IN_THIS_VERSION {
        assert!(CASES.iter().any(|c| c.0 == *case), "{case} is no case");
        assert!(need(key).is_err_and(|why| why.starts_with(&format!("untested: {key}: "))), "{key} has a product call: {case} must check it");
        assert!(method.starts_with("sandbox_"));
        assert_eq!(not_in_this_version_line(case, method), format!("UNSUPPORTED: {case}: the product has no {method} (not in this version)"));
    }
    // Every other case still drives the product.
    assert_eq!(CASES.len() - NOT_IN_THIS_VERSION.len(), 15);
}

#[test]
fn data_every_store_method_maps_to_one_product_call() {
    let keys: Vec<&str> = PRODUCT_CALLS.iter().map(|(k, _)| *k).collect();
    let unique: std::collections::BTreeSet<_> = keys.iter().collect();
    assert_eq!(unique.len(), keys.len(), "one row per method");
    for key in &keys {
        let method = key.split(':').next().unwrap();
        assert!(STORE_METHODS.contains(&method), "{key} is no Store method");
    }
    for method in STORE_METHODS.iter().filter(|m| **m != "life") {
        assert!(keys.contains(method), "{method} maps to no product call");
    }
    for step in [Life::StopStart, Life::DownUp, Life::Remove, Life::Clear] {
        assert!(keys.contains(&life_key(step)), "{step:?} maps to no product call");
    }
    for (key, call) in PRODUCT_CALLS {
        let named = match call {
            Call::Tool(n) | Call::Panel(n) | Call::App(n) | Call::Cli(n) | Call::File(n) | Call::Missing(n) => n,
        };
        assert!(!named.trim().is_empty(), "{key}: an unnamed call");
        if let Call::Tool(n) | Call::Panel(n) = call {
            assert!(n.starts_with("sandbox_"), "{key}: {n} is not a sandbox call");
        }
    }
    assert_eq!(need("delete"), Ok(Call::Panel("sandbox_volume_remove")));
    assert_eq!(need("life:clear"), Ok(Call::Tool("sandbox_clear")));
}

#[test]
fn data_a_missing_product_call_reads_as_untested() {
    assert_eq!(need("attach"), Ok(Call::Tool("sandbox_volume_attach")));
    assert_eq!(need("detach"), Ok(Call::Tool("sandbox_volume_detach")));
    for key in ["migrate", "plant_stale"] {
        let why = need(key).unwrap_err();
        assert!(why.starts_with(&format!("untested: {key}: ")), "{why}");
    }
    assert!(need("no_such_method").unwrap_err().starts_with("untested:"));
    // The panel's `unsupported` answer and an unknown method are untested; a refusal is not.
    let unsupported = json!({"ok": true, "result": {"ok": false, "code": "unsupported", "unavailable": true, "error": "not yet"}}).to_string();
    assert!(panel_answer("sandbox_backup", 200, &unsupported).unwrap_err().starts_with("untested: sandbox_backup"));
    assert!(panel_answer("sandbox_nope", 404, "{}").unwrap_err().starts_with("untested:"));
    let refused = json!({"ok": true, "result": {"ok": false, "code": "stale_generation", "error": "changed"}}).to_string();
    let why = panel_answer("sandbox_volume_remove", 200, &refused).unwrap_err();
    assert!(!why.starts_with("untested:") && why.contains("stale_generation"), "{why}");
    let fine = json!({"ok": true, "result": {"ok": true, "generation": 7}}).to_string();
    assert_eq!(panel_answer("sandbox_volumes", 200, &fine).unwrap()["generation"], 7);
    // The same for agent tools.
    let unknown = json!({"jsonrpc": "2.0", "error": {"code": -32602, "message": "Unknown tool: sandbox_nope"}});
    assert!(tool_answer("sandbox_nope", &unknown).unwrap_err().starts_with("untested:"));
    let said = |text: &str, err: bool| json!({"result": {"content": [{"type": "text", "text": text}], "isError": err}});
    assert!(!tool_answer("sandbox_stack_up", &said("{\"ok\": false, \"error\": \"bad file\"}", false)).unwrap_err().starts_with("untested:"));
    assert_eq!(tool_answer("sandbox_stack_up", &said("{\"revision\": \"r1\"}", false)).unwrap()["revision"], "r1");
    // And an untested call fails a case even when the scenario itself passed.
    assert!(verdict("c", Ok(Notes::new()), &["untested: migrate: x".into()]).unwrap_err().contains("untested: migrate"));
    assert!(verdict("c", Ok(Notes::new()), &[]).is_ok());
    assert!(verdict("c", Err("rows changed".into()), &[]).unwrap_err().contains("rows changed"));
}

#[test]
fn data_stacks_render_from_the_fixture() {
    let lock = lock();
    let platform = native_platform().unwrap();
    let run = Run::new();
    let names: Vec<String> = ["main", "copy", "main-old", "copy-other", "main.migrating"].iter().map(|s| stack_name(&run.ns, s)).collect();
    let unique: std::collections::BTreeSet<_> = names.iter().collect();
    assert_eq!(unique.len(), names.len(), "{names:?}");
    for n in &names {
        let b = n.as_bytes();
        assert!((1..=31).contains(&b.len()) && b[0].is_ascii_lowercase() && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-'), "{n}");
    }
    let compose = read("compose.yaml");
    let seeded = render(&compose, &names[0], 4242, &lock, platform, true).unwrap();
    assert!(seeded.contains("\n  seed:\n") && !seeded.contains("profiles:"), "the first start runs the seed");
    assert!(seeded.contains("\n  data: {}") && !seeded.contains("-data") && seeded.contains("127.0.0.1:4242:8080"), "no custom volume name");
    assert!(seeded.contains(&pinned(&lock, "PYTHON_IMAGE", Some(platform)).unwrap()));
    let later = render(&compose.replace("\r\n", "\n").replace('\n', "\r\n"), &names[0], 4242, &lock, platform, false).unwrap();
    assert!(!later.contains("seed:") && later.contains("\nnetworks:\n") && later.contains("  web:\n"), "later starts never seed");
}

#[test]
fn data_a_live_case_asks_for_an_engine_before_its_first_engine_call() {
    let none = json!({"ok": true, "images": false, "images_why": "Ducky's Linux VM is not set up on this PC yet, so images can't run."});
    let ready = json!({"ok": true, "images": true, "images_why": ""});
    let setting_up = json!({"ok": true, "images": false, "box": "setting_up", "images_why": "Images can't run here: Setting up the sandbox VM. Fix: Try again shortly."});
    let asks = std::cell::Cell::new(0);
    let answer = |status: &Value| -> R<Value> {
        asks.set(asks.get() + 1);
        Ok(status.clone())
    };
    // Not ready and not required: the unsupported line, with the product's own reason.
    let why = engine_gate(false, || answer(&none), UP).unwrap().expect("no engine reads as unsupported");
    assert_eq!(why, none["images_why"]);
    assert_eq!(asks.get(), 1, "asked once");
    assert_eq!(
        unsupported_line("data::live::data_cleanup_preview_removes_nothing", &why),
        "data::live::data_cleanup_preview_removes_nothing ... unsupported here: Ducky's Linux VM is not set up on this PC yet, so images can't run."
    );
    // Not ready and required: a failure naming the variable and the reason, never unsupported.
    let failed = engine_gate(true, || answer(&none), UP).unwrap_err();
    assert!(failed.contains(REQUIRE_ENGINE) && failed.contains("not set up on this PC"), "{failed}");
    // Ready: the case goes on, required or not.
    assert_eq!(engine_gate(false, || answer(&ready), UP), Ok(None));
    assert_eq!(engine_gate(true, || answer(&ready), UP), Ok(None));
    // Still setting up: asked again until ready; never ready is a failure, not unsupported.
    asks.set(0);
    let coming = engine_gate(false, || if asks.get() == 0 { answer(&setting_up) } else { answer(&ready) }, Duration::from_millis(20));
    assert_eq!((coming, asks.get()), (Ok(None), 2));
    assert!(engine_gate(false, || answer(&setting_up), Duration::ZERO).unwrap_err().contains("still setting up"));
    // A status call that breaks is a failure too, and an answer with no `images` is no engine.
    assert!(engine_gate(false, || Err("tool sandbox_open: no answer within 30 s (POST /mcp)".into()), UP).unwrap_err().starts_with("sandbox_open: "));
    assert!(matches!(engine_state(&json!({"ok": true})), EngineState::Missing(_)));
}

#[test]
fn data_a_card_left_open_is_cancelled_and_fails_its_case() {
    // What the window's `ui_rpc_pending_questions` answers: this run's card, and another chat's.
    let pending = json!([
        {"type": "ui_rpc_request", "request_id": "r1", "method": "ask_user", "params": {"conv_id": "fx-1-main", "questions": [{"id": "agent_permission", "prompt": "Allow sandbox_stack_up?"}]}},
        {"type": "ui_rpc_request", "request_id": "r2", "method": "ask_user", "params": {"conv_id": "someone-else", "title": "Pick one"}},
        {"type": "ui_rpc_request", "request_id": "r3", "method": "ask_user", "params": {"conv_id": "fx-1-foreign", "title": "Remove the volume?"}},
    ]);
    let calls = std::cell::RefCell::new(Vec::new());
    let panel = |method: &str, args: Value| -> R<Value> {
        calls.borrow_mut().push((method.to_string(), args));
        Ok(if method == "ui_rpc_pending_questions" { pending.clone() } else { json!(true) })
    };
    let left = close_questions(&["fx-1-main", "fx-1-foreign"], panel);
    assert_eq!(left, ["fx-1-main: Allow sandbox_stack_up?", "fx-1-foreign: Remove the volume?"]);
    // Only this run's cards are cancelled, each with the window's own Cancel.
    let calls = calls.into_inner();
    let cancelled: Vec<&Value> = calls.iter().filter(|(m, _)| m == "ui_rpc_respond").map(|(_, a)| a).collect();
    assert_eq!(cancelled.iter().map(|a| a["request_id"].as_str().unwrap()).collect::<Vec<_>>(), ["r1", "r3"]);
    assert!(cancelled.iter().all(|a| a["payload"]["cancelled"] == true));
    // The case that left them fails, naming them; a clean case does not.
    let failure = left_open_failure(&left).unwrap();
    assert!(failure.contains("2 question card(s) open") && failure.contains("Allow sandbox_stack_up?"), "{failure}");
    let caught = std::panic::catch_unwind(|| fail_if_left(&left)).unwrap_err();
    assert_eq!(caught.downcast_ref::<String>(), Some(&failure));
    assert_eq!(left_open_failure(&[]), None);
    fail_if_left(&[]);
    // No card, or a panel that does not answer: nothing left, nothing cancelled.
    assert!(close_questions(&["fx-1-main"], |_, _| Ok(json!([]))).is_empty());
    assert!(close_questions(&["fx-1-main"], |_, _| Err("no answer".into())).is_empty());
    // A card that could not be cancelled still fails its case, and says so.
    let stuck = close_questions(&["fx-1-main"], |method, _| if method == "ui_rpc_respond" { Err("gone".into()) } else { Ok(pending.clone()) });
    assert_eq!(stuck, ["fx-1-main: Allow sandbox_stack_up? (and it could not be cancelled)"]);
}

#[test]
fn data_a_call_with_no_answer_names_its_tool_and_limit() {
    let call = json!({"method": "tools/call", "params": {"name": "sandbox_stack_up"}});
    for kind in [std::io::ErrorKind::TimedOut, std::io::ErrorKind::WouldBlock] {
        let said = format!("{}: {}", asked(&call), why(&std::io::Error::from(kind), CALL, "POST /mcp"));
        assert_eq!(said, "tool sandbox_stack_up: no answer within 120 s (POST /mcp)");
    }
    assert_eq!(asked(&json!({"method": "initialize"})), "method initialize");
    let refused = why(&std::io::Error::from(std::io::ErrorKind::ConnectionRefused), CALL, "POST /mcp");
    assert!(refused.starts_with("POST /mcp: ") && !refused.contains("no answer"), "{refused}");
    // A listener that never answers: the real transport says the same.
    let quiet = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let said = rpc(quiet.local_addr().unwrap().port(), None, None, &call, Duration::from_secs(1)).unwrap_err();
    assert_eq!(said, "tool sandbox_stack_up: no answer within 1 s (POST /mcp)");
}

#[test]
fn data_a_hung_case_times_out() {
    let err = within("hang", Duration::from_millis(50), || std::thread::sleep(Duration::from_secs(2))).unwrap_err();
    assert!(err.contains("timed out"), "{err}");
    let err = within("boom", Duration::from_secs(5), || panic!("boom")).unwrap_err();
    assert!(err.contains("panicked"), "{err}");
}

#[test]
fn data_a_failed_case_cleans_only_owned_data() {
    let mut m = Model::new(Some(Bug::MigrateInPlace));
    let root = m.run.root.clone();
    let sibling = root.with_file_name(format!("{}-foreign", m.run.ns));
    std::fs::create_dir_all(&sibling).unwrap();
    std::fs::write(sibling.join(OWNER_FILE), FOREIGN_OWNER).unwrap();
    std::fs::write(sibling.join("sentinel"), "keep").unwrap();
    assert!(interrupted_migration(&mut m, &mut Notes::new()).is_err());
    assert!(root.join("stores").exists(), "the failure itself removes nothing");
    drop(m);
    assert!(!root.exists(), "the run's own data went with it");
    assert_eq!(std::fs::read_to_string(sibling.join("sentinel")).unwrap(), "keep");
    std::fs::remove_dir_all(&sibling).unwrap();
}
