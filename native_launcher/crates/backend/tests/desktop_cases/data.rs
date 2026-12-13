//! Database recovery through clear and migration (S9.22) on the S8.50 desktop fixture.
//!
//! Mounted as `#[path = "desktop_cases/data.rs"] mod data;` in `desktop_cases.rs`, so:
//!
//! | run | filter | cases |
//! |---|---|---|
//! | build / CI | `data::model::data_` plus `data::data_` | every case on [`Model`], and on the broken model it must fail |
//! | final test (S9.22) | `cargo test -p backend --test desktop_cases -- --ignored data::live::data_` | every case on the engine-backed store from [`product`] |
//!
//! Each scenario is written once against [`Store`] and returns `Err(why)` on a wrong outcome.
//! A live case with no test store fails ("untested"), never passes; a PC with no Linux image
//! platform prints `SKIP <case>: <why>`. Records land in `$CARGO_TARGET_TMPDIR/data-records/`.

use super::support::*;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

pub type R<T> = Result<T, String>;
pub type Notes = Map<String, Value>;
pub type Scenario = fn(&mut dyn Store, &mut Notes) -> R<()>;

/// The filters the S9.22 harness runs; each must match at least one case.
pub const FILTERS: &[&str] = &["data::live::data_", "data::model::data_"];
pub const MODEL_LIMIT: Duration = Duration::from_secs(30);
pub const LIVE_LIMIT: Duration = Duration::from_secs(300);

// ---------------------------------------------------------------- the seam

/// What happens to the running project between writing and reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Life {
    StopStart,
    DownUp,
    /// The containers are removed; the named volume stays.
    Remove,
    /// The sandbox is cleared: its volumes go, backups (kept outside it) stay.
    Clear,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    Interrupt,
    DiskFull,
}

/// One database store of the fixture (a named volume) seen through the application. The
/// engine-backed adapter implements it for the live run; [`Model`] for the plain one.
pub trait Store: Send {
    fn insert(&mut self, store: &str, row: &Value) -> R<()>;
    /// Flushes the database and stops the writer.
    fn checkpoint(&mut self, store: &str) -> R<()>;
    /// `/orders/<id>` through the API, or None when the store has no such order.
    fn read(&self, store: &str, id: i64) -> R<Option<String>>;
    /// `/hash` of the store's rows.
    fn hash(&self, store: &str) -> R<String>;
    /// The stores this run owns (leftovers included), never foreign ones.
    fn stores(&self) -> Vec<String>;
    fn life(&mut self, store: &str, step: Life) -> R<()>;
    fn backup(&mut self, store: &str, protect: bool) -> R<String>;
    fn backups(&self) -> Vec<String>;
    /// Test hook: changes one row inside the archive, leaving it valid JSON.
    fn corrupt(&mut self, backup: &str) -> R<()>;
    /// Restores into a fresh store only; validates the file and row hashes first.
    fn restore(&mut self, backup: &str, into: &str) -> R<()>;
    fn switch(&mut self, to: &str) -> R<()>;
    fn active(&self) -> String;
    fn migrate(&mut self, store: &str, fault: Option<Fault>) -> R<()>;
    /// Test hook: leaves a half-done migration behind, as a run that died would.
    fn plant_stale(&mut self, store: &str) -> R<()>;
    /// What the app does at start: removes this run's own leftovers.
    fn recover(&mut self) -> R<()>;
    fn attach(&mut self, store: &str, who: &str) -> R<()>;
    fn detach(&mut self, store: &str, who: &str);
    /// The confirmation that deletes `store` now; any change makes it stale.
    fn confirm(&self, store: &str) -> String;
    fn delete(&mut self, store: &str, confirm: &str) -> R<()>;
    /// Test hook: a store with a similar name that another owner holds, with a sentinel.
    fn plant_foreign(&mut self, name: &str) -> R<()>;
    fn foreign_intact(&self, name: &str) -> bool;
    /// Automatic prune: keeps the newest `keep` unprotected backups and every protected one.
    fn prune(&mut self, keep: usize) -> R<Vec<String>>;
    /// What a cleanup would remove, removing nothing.
    fn cleanup_preview(&mut self) -> Vec<String>;
    /// Uninstall simulation: stores and unprotected backups go, protected backups stay.
    fn uninstall(&mut self) -> R<()>;
}

// ---------------------------------------------------------------- the scenarios

const MAIN: &str = "main";
const COPY: &str = "copy";

fn check(ok: bool, why: impl Into<String>) -> R<()> {
    if ok { Ok(()) } else { Err(why.into()) }
}

fn probe() -> Value {
    json!({"id": 900, "item": "recovery probe", "qty": 1, "unit_cents": 100})
}

fn order_42_v1() -> String {
    json_file("expected.json")["order_42"]["v1"].as_str().unwrap().to_owned()
}

/// Seeds `main`, inserts the probe order, checkpoints and notes the hash.
fn seeded(s: &mut dyn Store, n: &mut Notes) -> R<String> {
    for row in json_file("seed/orders.json").as_array().unwrap() {
        s.insert(MAIN, row)?;
    }
    s.insert(MAIN, &probe())?;
    s.checkpoint(MAIN)?;
    let h = s.hash(MAIN)?;
    n.insert("hash_before".into(), h.clone().into());
    Ok(h)
}

/// Order 42 and the probe read back through the app from `store`, with the hash `h`.
fn intact(s: &dyn Store, store: &str, h: &str) -> R<()> {
    check(s.stores().iter().any(|x| x == store), format!("{store} is gone"))?;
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
    let b = s.backup(MAIN, false)?;
    s.life(MAIN, step)?;
    if step == Life::Clear {
        check(!s.stores().iter().any(|x| x == MAIN), "clear left the sandbox's volume")?;
        s.restore(&b, MAIN)?;
    }
    intact(s, MAIN, &h)?;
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
    s.switch(COPY)?;
    check(s.active() == COPY, "the replacement is not active")?;
    intact(s, COPY, &h)?;
    intact(s, MAIN, &h).map_err(|e| format!("the original was not kept until readback: {e}"))?;
    after(s, n, COPY)
}

fn migration_fault(s: &mut dyn Store, n: &mut Notes, fault: Fault) -> R<()> {
    let h = seeded(s, n)?;
    check(s.migrate(MAIN, Some(fault)).is_err(), format!("{fault:?}: the migration reported success"))?;
    s.recover()?;
    check(s.stores() == [MAIN], format!("{fault:?}: left {:?}", s.stores()))?;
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
    check(!s.stores().iter().any(|x| x == COPY), "the refused restore left a store")?;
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
    check(s.stores() == [MAIN], format!("a dead run's leftover stayed: {:?}", s.stores()))?;
    s.migrate(MAIN, None)?;
    intact(s, MAIN, &h)?;
    after(s, n, MAIN)
}

fn stale_confirmation(s: &mut dyn Store, n: &mut Notes) -> R<()> {
    let h = seeded(s, n)?;
    let b = s.backup(MAIN, false)?;
    s.restore(&b, COPY)?;
    let old = s.confirm(COPY);
    s.backup(MAIN, false)?;
    check(s.delete(COPY, &old).is_err(), "a stale confirmation deleted a store")?;
    check(s.delete(COPY, "yes").is_err(), "a wrong confirmation deleted a store")?;
    intact(s, COPY, &h)?;
    after(s, n, COPY)
}

fn concurrent_attach(s: &mut dyn Store, n: &mut Notes) -> R<()> {
    let h = seeded(s, n)?;
    s.attach(MAIN, "writer-a")?;
    check(s.attach(MAIN, "writer-b").is_err(), "two writers attached to one store")?;
    s.detach(MAIN, "writer-a");
    s.attach(MAIN, "writer-b")?;
    s.detach(MAIN, "writer-b");
    intact(s, MAIN, &h)?;
    after(s, n, MAIN)
}

fn foreign_cleanup(s: &mut dyn Store, n: &mut Notes) -> R<()> {
    let h = seeded(s, n)?;
    let foreign = format!("{MAIN}-old");
    s.plant_foreign(&foreign)?;
    let c = s.confirm(&foreign);
    check(s.delete(&foreign, &c).is_err(), "deleted a similarly named foreign store")?;
    check(!s.cleanup_preview().contains(&foreign), "the cleanup preview lists a foreign store")?;
    check(s.foreign_intact(&foreign), "the foreign sentinel changed")?;
    intact(s, MAIN, &h)?;
    after(s, n, MAIN)
}

fn retention(s: &mut dyn Store, n: &mut Notes) -> R<()> {
    seeded(s, n)?;
    let kept = s.backup(MAIN, true)?;
    let all: Vec<String> = (0..3).map(|_| s.backup(MAIN, false)).collect::<R<_>>()?;
    n.insert("protected".into(), json!([kept]));
    let removed = s.prune(1)?;
    check(removed == all[..2], format!("prune removed {removed:?}, not the two oldest unprotected"))?;
    let left = s.backups();
    check(left.contains(&kept), "prune removed a protected backup")?;
    check(left.contains(&all[2]), "prune removed the newest backup")?;
    let h = s.hash(MAIN)?;
    s.restore(&kept, COPY)?;
    intact(s, COPY, &h)
}

fn cleanup_preview(s: &mut dyn Store, n: &mut Notes) -> R<()> {
    let h = seeded(s, n)?;
    let kept = s.backup(MAIN, true)?;
    let loose = s.backup(MAIN, false)?;
    s.restore(&loose, COPY)?;
    let (stores, backups) = (s.stores(), s.backups());
    let preview = s.cleanup_preview();
    check(preview.contains(&COPY.to_owned()) && preview.contains(&loose), format!("preview misses owned data: {preview:?}"))?;
    check(!preview.contains(&kept) && !preview.contains(&MAIN.to_owned()), format!("preview offers protected data: {preview:?}"))?;
    check(s.stores() == stores && s.backups() == backups, "the preview removed something")?;
    intact(s, MAIN, &h)?;
    after(s, n, MAIN)
}

fn uninstall_keeps_backups(s: &mut dyn Store, n: &mut Notes) -> R<()> {
    let h = seeded(s, n)?;
    let kept = s.backup(MAIN, true)?;
    n.insert("protected".into(), json!([kept]));
    s.uninstall()?;
    check(s.stores().is_empty(), format!("uninstall left {:?}", s.stores()))?;
    check(s.backups() == [kept.clone()], format!("uninstall kept {:?}", s.backups()))?;
    s.restore(&kept, MAIN)?;
    intact(s, MAIN, &h)?;
    after(s, n, MAIN)
}

fn explicit_delete(s: &mut dyn Store, n: &mut Notes) -> R<()> {
    let h = seeded(s, n)?;
    let b = s.backup(MAIN, false)?;
    s.restore(&b, COPY)?;
    let foreign = format!("{COPY}-other");
    s.plant_foreign(&foreign)?;
    let c = s.confirm(MAIN);
    check(s.delete(MAIN, &c).is_err(), "deleted the active store")?;
    let c = s.confirm(COPY);
    s.delete(COPY, &c)?;
    check(!s.stores().iter().any(|x| x == COPY), "the test copy is still there")?;
    check(s.foreign_intact(&foreign), "the foreign store changed")?;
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
    ClearDropsBackups,
    SwitchDropsOriginal,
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
    attached: BTreeMap<String, String>,
    backups: Vec<Backup>,
}

const FOREIGN_OWNER: &str = "ducky-fx-foreign-owner";
const STALE: &str = ".migrating";

impl Model {
    pub fn new(bug: Option<Bug>) -> Model {
        let run = Run::new();
        std::fs::create_dir_all(run.root.join("stores")).unwrap();
        std::fs::create_dir_all(run.root.join("backups")).unwrap();
        Model { run, bug, gen: 0, active: MAIN.into(), attached: BTreeMap::new(), backups: vec![] }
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

    fn stores(&self) -> Vec<String> {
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

    fn life(&mut self, store: &str, step: Life) -> R<()> {
        let lost = match step {
            Life::StopStart => self.bug(Bug::StopLosesVolume),
            Life::DownUp => self.bug(Bug::DownDropsVolume),
            Life::Remove => self.bug(Bug::RemoveDropsVolume),
            Life::Clear => true,
        };
        if step == Life::Clear {
            self.attached.clear();
            for s in self.stores() {
                self.drop_store(&s)?;
            }
            if self.bug(Bug::ClearDropsBackups) {
                self.backups.clear();
            }
        } else if lost {
            self.drop_store(store)?;
        }
        Ok(())
    }

    fn backup(&mut self, store: &str, protect: bool) -> R<String> {
        let rows = self.rows(store)?;
        let id = format!("b{}", self.gen);
        let bytes = Value::from(rows.clone()).to_string();
        std::fs::write(self.archive(&id), &bytes).map_err(|e| e.to_string())?;
        self.backups.push(Backup { id: id.clone(), file_sha: sha(bytes.as_bytes()), rows_hash: data_hash(&rows), protected: protect });
        self.gen += 1;
        Ok(id)
    }

    fn backups(&self) -> Vec<String> {
        self.backups.iter().map(|b| b.id.clone()).collect()
    }

    fn corrupt(&mut self, backup: &str) -> R<()> {
        let path = self.archive(backup);
        let mut rows: Vec<Value> = serde_json::from_str(&std::fs::read_to_string(&path).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        rows[0]["qty"] = (rows[0]["qty"].as_i64().unwrap_or_default() + 1).into();
        std::fs::write(&path, Value::from(rows).to_string()).map_err(|e| e.to_string())
    }

    fn restore(&mut self, backup: &str, into: &str) -> R<()> {
        if self.stores().iter().any(|s| s == into) {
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
        self.write(into, &rows)
    }

    fn switch(&mut self, to: &str) -> R<()> {
        self.hash(to)?;
        let old = std::mem::replace(&mut self.active, to.into());
        if self.bug(Bug::SwitchDropsOriginal) {
            self.drop_store(&old)?;
        }
        self.gen += 1;
        Ok(())
    }

    fn active(&self) -> String {
        self.active.clone()
    }

    fn migrate(&mut self, store: &str, fault: Option<Fault>) -> R<()> {
        let temp = format!("{store}{STALE}");
        if self.stores().contains(&temp) {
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
        for s in self.stores().into_iter().filter(|s| s.ends_with(STALE)) {
            self.drop_store(&s)?;
        }
        Ok(())
    }

    fn attach(&mut self, store: &str, who: &str) -> R<()> {
        if let Some(other) = self.attached.get(store).filter(|o| *o != who) {
            if !self.bug(Bug::SharedAttach) {
                return Err(format!("{store} is attached to {other}"));
            }
        }
        self.attached.insert(store.into(), who.into());
        Ok(())
    }

    fn detach(&mut self, store: &str, who: &str) {
        if self.attached.get(store).is_some_and(|w| w == who) {
            self.attached.remove(store);
        }
    }

    fn confirm(&self, store: &str) -> String {
        format!("delete {store} at {}", self.gen)
    }

    fn delete(&mut self, store: &str, confirm: &str) -> R<()> {
        let fresh = confirm == self.confirm(store) || (self.bug(Bug::StaleToken) && confirm.starts_with(&format!("delete {store} ")));
        if !fresh {
            return Err(format!("stale or wrong confirmation for {store}"));
        }
        if store == self.active {
            return Err(format!("{store} is the active store"));
        }
        if let Some(who) = self.attached.get(store) {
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
            for s in self.stores() {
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

    fn foreign_intact(&self, name: &str) -> bool {
        let d = self.dir(name);
        std::fs::read_to_string(d.join("sentinel")).is_ok_and(|s| s == "keep") && std::fs::read_to_string(d.join(OWNER_FILE)).is_ok_and(|o| o == FOREIGN_OWNER)
    }

    fn prune(&mut self, keep: usize) -> R<Vec<String>> {
        let all_count = !self.bug(Bug::PruneProtected);
        let candidates: Vec<String> = self.backups.iter().filter(|b| !(all_count && b.protected)).map(|b| b.id.clone()).collect();
        let removed: Vec<String> = candidates[..candidates.len().saturating_sub(keep)].to_vec();
        for id in &removed {
            std::fs::remove_file(self.archive(id)).map_err(|e| e.to_string())?;
        }
        self.backups.retain(|b| !removed.contains(&b.id));
        Ok(removed)
    }

    fn cleanup_preview(&mut self) -> Vec<String> {
        let mut out: Vec<String> = self.stores().into_iter().filter(|s| *s != self.active).collect();
        out.extend(self.backups.iter().filter(|b| !b.protected).map(|b| b.id.clone()));
        if self.bug(Bug::PreviewDeletes) {
            for s in out.clone() {
                let _ = self.drop_store(&s);
            }
        }
        out
    }

    fn uninstall(&mut self) -> R<()> {
        for s in self.stores() {
            self.drop_store(&s)?;
        }
        let drop_all = self.bug(Bug::UninstallDropsBackups);
        for b in self.backups.iter().filter(|b| drop_all || !b.protected) {
            std::fs::remove_file(self.archive(&b.id)).map_err(|e| e.to_string())?;
        }
        self.backups.retain(|b| !drop_all && b.protected);
        self.attached.clear();
        Ok(())
    }
}

// ---------------------------------------------------------------- running a case

/// Runs `f` on its own thread; a case that hangs fails after `limit` instead of the suite.
pub fn within<T: Send + 'static>(case: &str, limit: Duration, f: impl FnOnce() -> T + Send + 'static) -> R<T> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    // ponytail: a timed-out thread keeps running until it ends; its Run cleans up then.
    rx.recv_timeout(limit).map_err(|_| format!("{case} timed out after {limit:?}"))
}

fn run_on(case: &str, store: Box<dyn Store>, scenario: Scenario, limit: Duration) -> R<Notes> {
    within(case, limit, move || {
        let mut store = store;
        let mut notes = Notes::new();
        scenario(&mut *store, &mut notes).map(|_| notes)
    })?
}

/// Why the live store isn't there: a missing platform capability is skipped out loud; a
/// store nobody connected is a failure ("untested"), never a pass.
pub enum Unavailable {
    Platform(String),
    Missing(String),
}

/// The engine-backed store for the live run (S9.22 host adapters).
pub fn product() -> Result<Box<dyn Store>, Unavailable> {
    if native_platform().is_none() {
        return Err(Unavailable::Platform(format!("no Linux image platform for {}", std::env::consts::ARCH)));
    }
    // ponytail: the host adapter owner connects the engine-backed store here.
    Err(Unavailable::Missing("no engine-backed test store is connected (DUCKY_DATA_ADAPTER)".into()))
}

fn live(case: &str, scenario: Scenario) {
    let store = match product() {
        Ok(s) => s,
        Err(Unavailable::Platform(why)) => return eprintln!("SKIP {case}: {why}"),
        Err(Unavailable::Missing(why)) => panic!("{case} untested: {why}"),
    };
    let mut notes = run_on(case, store, scenario, LIVE_LIMIT).unwrap_or_else(|e| panic!("{case}: {e}"));
    notes.insert("case".into(), case.into());
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("data-records");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(format!("{case}.json")), Value::Object(notes).to_string()).unwrap();
}

/// The plain check: passes on the model, and fails on the model with its bug.
fn model_case(case: &str, scenario: Scenario, bug: Bug) {
    let notes = run_on(case, Box::new(Model::new(None)), scenario, MODEL_LIMIT).unwrap_or_else(|e| panic!("{case}: {e}"));
    assert!(notes["hash_before"].as_str().is_some_and(|h| h.starts_with("sha256:")), "{case}: no hash recorded");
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
            $(#[test] #[ignore = "live S9.22: needs the engine-backed test store"] fn $name() { live(stringify!($name), $scenario) })*
        }
    };
}

cases! {
    data_order_survives_stop_start => stop_start, Bug::StopLosesVolume;
    data_order_survives_down_up => down_up, Bug::DownDropsVolume;
    data_order_survives_container_removal => removal, Bug::RemoveDropsVolume;
    data_order_restores_after_sandbox_clear => sandbox_clear, Bug::ClearDropsBackups;
    data_backup_restores_to_a_separate_store_and_switches => restore_and_switch, Bug::SwitchDropsOriginal;
    data_interrupted_migration_keeps_the_original => interrupted_migration, Bug::MigrateInPlace;
    data_full_disk_migration_keeps_the_original => full_disk, Bug::IgnoreDiskSpace;
    data_corrupt_archive_is_refused => corrupt_archive, Bug::SkipVerify;
    data_stale_leftover_is_recovered => stale_state, Bug::KeepStale;
    data_stale_confirmation_is_refused => stale_confirmation, Bug::StaleToken;
    data_concurrent_attach_is_refused => concurrent_attach, Bug::SharedAttach;
    data_foreign_fixture_cleanup_is_refused => foreign_cleanup, Bug::CleanupByPrefix;
    data_prune_keeps_protected_backups => retention, Bug::PruneProtected;
    data_cleanup_preview_removes_nothing => cleanup_preview, Bug::PreviewDeletes;
    data_uninstall_keeps_protected_backups => uninstall_keeps_backups, Bug::UninstallDropsBackups;
    data_explicit_delete_removes_only_the_test_copy => explicit_delete, Bug::DeleteAll;
}

// ---------------------------------------------------------------- the harness itself

const ALL_BUGS: &[Bug] = &[
    Bug::StopLosesVolume,
    Bug::DownDropsVolume,
    Bug::RemoveDropsVolume,
    Bug::ClearDropsBackups,
    Bug::SwitchDropsOriginal,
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
fn data_a_hung_case_times_out() {
    let err = within("hang", Duration::from_millis(50), || std::thread::sleep(Duration::from_secs(2))).unwrap_err();
    assert!(err.contains("timed out"), "{err}");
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

#[test]
fn data_an_unconnected_live_store_is_untested_not_passed() {
    match product() {
        Err(Unavailable::Missing(why)) => assert!(why.contains("not") || why.contains("no "), "{why}"),
        Err(Unavailable::Platform(why)) => eprintln!("SKIP data_an_unconnected_live_store_is_untested_not_passed: {why}"),
        Ok(_) => {}
    }
    if native_platform().is_some() && product().is_err() {
        let caught = std::panic::catch_unwind(|| live("data_probe", stop_start));
        assert!(caught.is_err(), "a live case with no store must fail");
    }
}
