//! Moving Ducky's machine to a newly pinned engine client (S6.15).
//!
//! Each runtime unpacks into `tools/sandbox/<name>-<version>`, so a new pin lands beside the
//! old one. `<app data>/podman/engine.json` keeps the client that last started the machine
//! and the one before it (the rollback). `ensure_ready` calls [`switch`] before it starts the
//! machine: when the pin differs and nothing runs, the machine is stopped, started with the
//! new client and checked (`podman info`); only then is the new version written down. A client
//! that can't start it puts the old one back. Nothing is reset to update.
//!
//! No agent tool starts an update, and none happens in the middle of a command: callers hold
//! the engine's one-caller-at-a-time lock. Everything here blocks.
#![allow(clippy::disallowed_methods)]

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

/// One engine client: its version and the folder it was unpacked into.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Client {
    pub version: String,
    pub dir: PathBuf,
}

/// `engine.json`: the client that last started the machine and the one kept for rollback.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    pub current: Client,
    pub rollback: Option<Client>,
}

fn client_json(c: &Client) -> Value {
    json!({"version": c.version, "dir": c.dir.to_string_lossy()})
}

fn client_from(v: &Value) -> Option<Client> {
    Some(Client { version: v["version"].as_str()?.to_string(), dir: PathBuf::from(v["dir"].as_str()?) })
}

/// `<app data>/podman/engine.json`.
pub fn record_path(app_data: &Path) -> PathBuf {
    app_data.join("podman").join("engine.json")
}

/// The record, or None when missing or unreadable (the machine was never started by a pin).
pub fn read_record(path: &Path) -> Option<Record> {
    let v: Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    Some(Record { current: client_from(&v["current"])?, rollback: client_from(&v["rollback"]) })
}

/// Writes the record through `<path>.part` and a rename, so a crash never leaves half of it.
pub fn write_record(path: &Path, r: &Record) -> std::io::Result<()> {
    let v = json!({"current": client_json(&r.current), "rollback": r.rollback.as_ref().map(client_json)});
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let part = path.with_extension("json.part");
    std::fs::write(&part, serde_json::to_vec_pretty(&v).unwrap_or_default())?;
    std::fs::rename(&part, path)
}

/// What [`switch`] needs from the machine.
pub trait Machine {
    /// Something runs in it (a box, a stack, a build).
    fn busy(&self) -> bool;
    /// Saved data in it has a verified recovery copy (S7.16), or there is none.
    fn recovery_verified(&self) -> bool;
    fn stop(&mut self) -> Result<(), String>;
    fn start_with(&mut self, client: &Client) -> Result<(), String>;
    /// `podman info` through `client` answered.
    fn info_ok(&mut self, client: &Client) -> bool;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The machine already runs on the pinned client.
    Current,
    /// No record yet: the pinned client is written down as the one in use.
    Adopted,
    /// Work runs in the machine (or recovery is not verified): the switch waits.
    Waiting(String),
    /// The machine moved to the pinned client; the old one is kept for rollback.
    Switched { from: String, to: String },
    /// The pinned client could not start it: the old client and data stay.
    KeptOld { reason: String, recovery: String },
}

impl Outcome {
    /// The machine was stopped and started: a new VM run.
    pub fn touched(&self) -> bool {
        matches!(self, Outcome::Switched { .. } | Outcome::KeptOld { .. })
    }
}

/// Podman's words for data or a machine file another version wrote and this one can't open.
// ponytail: words, since Podman has no exit code for it; a new wording reads as `failed`.
const OLD_DATA: [&str; 4] = ["incompatible machine config", "boltdb", "schema version", "database version"];

/// An update as the tab shows it (EngineBar's `SandboxVmUpgrade`); None when there is none.
pub fn shown(out: &Outcome, from: &str, to: &str) -> Option<Value> {
    let (state, detail) = match out {
        Outcome::Current | Outcome::Adopted | Outcome::Switched { .. } => return None,
        Outcome::Waiting(why) => ("waiting", why),
        Outcome::KeptOld { reason, .. } => {
            let said = reason.to_lowercase();
            (if OLD_DATA.iter().any(|words| said.contains(words)) { "migration_offered" } else { "failed" }, reason)
        }
    };
    Some(json!({"state": state, "from_version": from, "to_version": to, "detail": detail.trim().trim_end_matches('.')}))
}

/// Moves the machine to `pinned` when it may. `save` writes the record (only after a good start).
pub fn switch(
    record: Option<&Record>,
    pinned: &Client,
    machine: &mut dyn Machine,
    mut save: impl FnMut(&Record) -> Result<(), String>,
) -> Outcome {
    let Some(record) = record else {
        return match save(&Record { current: pinned.clone(), rollback: None }) {
            Ok(()) => Outcome::Adopted,
            Err(e) => Outcome::Waiting(format!("can't write engine.json: {e}")),
        };
    };
    if record.current.version == pinned.version {
        return Outcome::Current;
    }
    if machine.busy() {
        return Outcome::Waiting("Sandbox work is running; the engine update waits until it stops.".into());
    }
    if !machine.recovery_verified() {
        return Outcome::Waiting("Saved sandbox data has no verified recovery copy yet; the engine update waits.".into());
    }
    let old = &record.current;
    let recovery = format!("Ducky kept engine {} and your data; the update to {} can be tried again from the engine bar.", old.version, pinned.version);
    if let Err(e) = machine.stop() {
        return Outcome::Waiting(format!("The sandbox VM did not stop ({e}); the engine update waits."));
    }
    let failed = match machine.start_with(pinned) {
        Err(e) => Some(e),
        Ok(()) if !machine.info_ok(pinned) => Some("podman info did not answer".into()),
        Ok(()) => None,
    };
    if let Some(reason) = failed {
        // Back to the client that worked; its record is untouched.
        let _ = machine.stop();
        let back = machine.start_with(old).err().map(|e| format!(" (restarting with {} also failed: {e})", old.version)).unwrap_or_default();
        return Outcome::KeptOld { reason: format!("engine {} could not start the sandbox VM: {reason}{back}", pinned.version), recovery };
    }
    match save(&Record { current: pinned.clone(), rollback: Some(old.clone()) }) {
        Ok(()) => Outcome::Switched { from: old.version.clone(), to: pinned.version.clone() },
        Err(e) => Outcome::KeptOld { reason: format!("can't write engine.json: {e}"), recovery },
    }
}

/// `<name>-<version>` folders under `base` that may go: Ducky's own (`name-` and a version
/// of digits and dots), not the current client, not the rollback, not `referenced`. Nothing
/// goes before recovery is verified.
pub fn old_folders(base: &Path, name: &str, record: &Record, referenced: &[PathBuf], recovery_verified: bool) -> Vec<PathBuf> {
    if !recovery_verified {
        return Vec::new();
    }
    let prefix = format!("{name}-");
    let keep: Vec<&Path> = std::iter::once(record.current.dir.as_path())
        .chain(record.rollback.as_ref().map(|c| c.dir.as_path()))
        .chain(referenced.iter().map(PathBuf::as_path))
        .collect();
    let Ok(dir) = std::fs::read_dir(base) else { return Vec::new() };
    let mut out: Vec<PathBuf> = dir
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter(|e| {
            let file = e.file_name().to_string_lossy().into_owned();
            file.strip_prefix(&prefix).is_some_and(|v| v.starts_with(|c: char| c.is_ascii_digit()) && v.chars().all(|c| c.is_ascii_digit() || c == '.'))
        })
        .map(|e| e.path())
        .filter(|p| !keep.iter().any(|k| k == p))
        .collect();
    out.sort();
    out
}

/// Deletes [`old_folders`] after a good start; returns what went.
pub fn remove_old(base: &Path, name: &str, record: &Record, referenced: &[PathBuf], recovery_verified: bool) -> Vec<PathBuf> {
    old_folders(base, name, record, referenced, recovery_verified)
        .into_iter()
        .filter(|p| std::fs::remove_dir_all(p).is_ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Fake {
        busy: bool,
        unrecovered: bool,
        bad: Vec<String>,
        log: Vec<String>,
    }

    impl Machine for Fake {
        fn busy(&self) -> bool {
            self.busy
        }
        fn recovery_verified(&self) -> bool {
            !self.unrecovered
        }
        fn stop(&mut self) -> Result<(), String> {
            self.log.push("stop".into());
            Ok(())
        }
        fn start_with(&mut self, c: &Client) -> Result<(), String> {
            self.log.push(format!("start {}", c.version));
            if self.bad.contains(&c.version) { Err("exit 125".into()) } else { Ok(()) }
        }
        fn info_ok(&mut self, c: &Client) -> bool {
            self.log.push(format!("info {}", c.version));
            true
        }
    }

    fn client(base: &Path, v: &str) -> Client {
        Client { version: v.into(), dir: base.join(format!("podman-{v}")) }
    }

    fn rec(base: &Path) -> Record {
        Record { current: client(base, "5.4.0"), rollback: None }
    }

    fn temp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ducky-upgrade-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_new_pin_unpacks_beside_the_old_one() {
        let base = Path::new("/tools/sandbox");
        assert_ne!(client(base, "5.4.0").dir, client(base, "5.5.1").dir);
        assert_eq!(client(base, "5.5.1").dir.parent(), client(base, "5.4.0").dir.parent());
    }

    #[test]
    fn the_record_survives_a_round_trip() {
        let dir = temp("rec");
        let path = record_path(&dir);
        assert_eq!(read_record(&path), None);
        let r = Record { current: client(&dir, "5.5.1"), rollback: Some(client(&dir, "5.4.0")) };
        write_record(&path, &r).unwrap();
        assert_eq!(read_record(&path), Some(r));
        assert!(!path.with_extension("json.part").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_idle_machine_moves_to_the_new_client() {
        let base = Path::new("/t");
        let mut m = Fake::default();
        let mut saved = None;
        let out = switch(Some(&rec(base)), &client(base, "5.5.1"), &mut m, |r| { saved = Some(r.clone()); Ok(()) });
        assert_eq!(out, Outcome::Switched { from: "5.4.0".into(), to: "5.5.1".into() });
        assert_eq!(m.log, ["stop", "start 5.5.1", "info 5.5.1"]);
        let saved = saved.unwrap();
        assert_eq!(saved.current.version, "5.5.1");
        assert_eq!(saved.rollback.unwrap().version, "5.4.0", "the rollback client is kept");
        // Same pin: nothing happens.
        let mut idle = Fake::default();
        assert_eq!(switch(Some(&rec(base)), &client(base, "5.4.0"), &mut idle, |_| Ok(())), Outcome::Current);
        assert!(idle.log.is_empty());
        assert_eq!(switch(None, &client(base, "5.4.0"), &mut idle, |_| Ok(())), Outcome::Adopted);
    }

    #[test]
    fn a_client_that_cannot_start_the_machine_keeps_the_old_one() {
        let base = Path::new("/t");
        let mut m = Fake { bad: vec!["5.5.1".into()], ..Fake::default() };
        let mut saved = 0;
        let out = switch(Some(&rec(base)), &client(base, "5.5.1"), &mut m, |_| { saved += 1; Ok(()) });
        let Outcome::KeptOld { reason, recovery } = out else { panic!("{out:?}") };
        assert!(reason.contains("5.5.1") && recovery.contains("5.4.0"));
        assert_eq!(saved, 0, "the record still names the old client");
        assert_eq!(m.log.last().unwrap(), "start 5.4.0", "the machine is back on the old client");
    }

    #[test]
    fn nothing_switches_while_a_stack_runs() {
        let base = Path::new("/t");
        for mut m in [Fake { busy: true, ..Fake::default() }, Fake { unrecovered: true, ..Fake::default() }] {
            let out = switch(Some(&rec(base)), &client(base, "5.5.1"), &mut m, |_| panic!("nothing saved"));
            assert!(matches!(out, Outcome::Waiting(_)), "{out:?}");
            assert!(m.log.is_empty(), "the machine is not touched");
        }
    }

    #[test]
    fn a_migration_with_running_containers_is_refused() {
        let (engine, fake, dir) = crate::sandbox::vm::engine::tests::pinned_engine("migrate-busy");
        let row = |name: &str, labels: &str| format!(r#"{{"Id":"{name}","Names":["{name}"],"State":"running","Labels":{labels}}}"#);
        for (rows, said) in [
            (vec![row("web", "{}"), row("db", "{}")], "Stop web and db first."),
            (vec![row("web", "{}")], "Stop web first."),
            (vec![row("ducky-chat-a", r#"{"ducky.box":"1"}"#)], "A sandbox's Linux box still runs. Stop the VM, then migrate."),
        ] {
            *fake.ps.lock().unwrap() = format!("[{}]", rows.join(","));
            assert_eq!(engine.migrate(), Err(said.to_string()));
        }
        assert!(fake.up_log.lock().unwrap().is_empty(), "the machine is not touched");
        assert_eq!(read_record(&record_path(&dir)).unwrap().current.version, "5.4.0");
        // Nothing runs: it moves, starts whole, and there is nothing left to migrate.
        *fake.ps.lock().unwrap() = "[]".into();
        assert_eq!(engine.migrate(), Ok(json!({"ok": true, "from_version": "5.4.0", "to_version": "5.5.1"})));
        assert_eq!(read_record(&record_path(&dir)).unwrap().current.version, "5.5.1");
        assert_eq!(fake.starts.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(engine.upgrade(), None);
        assert_eq!(engine.migrate(), Err(crate::sandbox::vm::engine::NO_UPDATE.to_string()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_migration_keeps_the_old_engine() {
        let (engine, fake, dir) = crate::sandbox::vm::engine::tests::pinned_engine("migrate-failed");
        fake.up_bad.lock().unwrap().push("5.5.1".into());
        let said = engine.migrate().unwrap_err();
        assert!(said.contains("5.5.1 could not start") && said.contains("Ducky kept engine 5.4.0 and your data"), "{said}");
        assert_eq!(fake.up_log.lock().unwrap().last().unwrap(), "start 5.4.0");
        assert_eq!(read_record(&record_path(&dir)).unwrap().current.version, "5.4.0");
        assert_eq!(engine.upgrade().unwrap()["state"], "failed");
        // The person may try again, and a client that now starts takes over.
        fake.up_bad.lock().unwrap().clear();
        assert_eq!(engine.migrate().unwrap()["to_version"], "5.5.1");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn old_folders_go_after_a_good_start() {
        let base = temp("old");
        for f in ["podman-5.3.0", "podman-5.4.0", "podman-5.5.1", "podman-5.2.0", "podman-5.5.1.part", "podman-x", "node-24.21.0"] {
            std::fs::create_dir_all(base.join(f)).unwrap();
        }
        let r = Record { current: client(&base, "5.5.1"), rollback: Some(client(&base, "5.4.0")) };
        let used = [base.join("podman-5.2.0")];
        assert!(old_folders(&base, "podman", &r, &used, false).is_empty(), "never before recovery is verified");
        assert_eq!(remove_old(&base, "podman", &r, &used, true), [base.join("podman-5.3.0")]);
        for kept in ["podman-5.4.0", "podman-5.5.1", "podman-5.2.0", "podman-5.5.1.part", "podman-x", "node-24.21.0"] {
            assert!(base.join(kept).is_dir(), "{kept}");
        }
        std::fs::remove_dir_all(&base).unwrap();
    }
}
