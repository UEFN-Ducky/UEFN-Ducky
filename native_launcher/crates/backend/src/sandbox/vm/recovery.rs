//! What an earlier Ducky left behind: found, shown, and kept or removed.

use super::*;

// ---------------------------------------------------------------- rows left running after a crash

/// What the Recovery view may ask [`recover`] for.
pub const RECOVERY_ACTIONS: [&str; 3] = ["adopt", "stop_all", "forget"];

/// One container, stack or pod an earlier run of Ducky left running.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Orphan {
    /// `container`, `stack` or `pod`.
    pub kind: &'static str,
    pub name: String,
    /// The recorded owner: the row's exact `ducky.chat` label.
    pub conv_id: String,
    pub image: String,
    pub ports: Vec<u16>,
    /// Its containers' ids (what the book records) and names (what `podman stop` gets).
    pub ids: Vec<String>,
    pub containers: Vec<String>,
}

impl Orphan {
    pub fn id(&self) -> String {
        format!("{}:{}:{}", self.kind, self.conv_id, self.name)
    }

    /// The tab's `SandboxRow`. It has no pod kind: a pod shows as a group, like a stack.
    pub(super) fn to_json(&self, at: u64) -> Value {
        let mut row = serde_json::json!({
            "id": self.id(), "kind": if self.kind == "container" { "container" } else { "stack" }, "name": self.name,
            "state": "running", "budget": "containers", "updated": at, "conv_id": self.conv_id, "ports": self.ports,
        });
        if self.kind == "stack" {
            row["project"] = self.name.as_str().into();
        }
        if !self.image.is_empty() {
            row["image"] = self.image.as_str().into();
        }
        row
    }
}

/// The tab's `SandboxRecoveryState`, plus the `generation` a later [`recover`] must name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecoveryState {
    pub orphans: Vec<Orphan>,
    pub generation: u64,
    /// Why nothing is listed (the engine is not running); empty while it is.
    pub note: String,
    /// Unix seconds of this listing.
    pub at: u64,
}

impl RecoveryState {
    pub fn to_json(&self) -> Value {
        let needed = !self.orphans.is_empty();
        let mut out = serde_json::json!({
            "needed": needed,
            "orphans": self.orphans.iter().map(|o| o.to_json(self.at)).collect::<Vec<_>>(),
            "actions": if needed { RECOVERY_ACTIONS.to_vec() } else { Vec::new() },
            "generation": self.generation,
            "engine": if self.note.is_empty() { "running" } else { "stopped" },
        });
        if !self.note.is_empty() {
            out["note"] = self.note.as_str().into();
        }
        out
    }
}

/// What one [`recover`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recovered {
    pub action: String,
    /// The generation after it (the next click sends this one).
    pub generation: u64,
    /// Rows the action was done for, by name.
    pub done: Vec<String>,
    /// Rows it left as they were, each with why.
    pub left: Vec<(String, String)>,
    pub at: u64,
}

impl Recovered {
    /// The tab's `SandboxJob` (`action: "recover"`, already finished), plus what it did.
    pub fn to_json(&self) -> Value {
        let failed = self.done.is_empty() && !self.left.is_empty();
        let mut out = serde_json::json!({
            "id": format!("recover-{}-{}", self.action, self.generation), "action": "recover",
            "state": if failed { "failed" } else { "done" }, "started": self.at, "ended": self.at,
            "verb": self.action, "generation": self.generation, "rows": self.done,
            "left": self.left.iter().map(|(name, why)| serde_json::json!({"name": name, "why": why})).collect::<Vec<_>>(),
        });
        if !self.left.is_empty() {
            out["error"] = self.left.iter().map(|(name, why)| format!("{name}: {why}")).collect::<Vec<_>>().join(" ").into();
        }
        out
    }
}

/// The orphan records of this run: what the last listing found, and the container ids
/// already adopted or forgotten (never listed again).
// ponytail: in memory, so a forgotten row is listed again after Ducky restarts; save `settled` if that bothers.
#[derive(Default)]
pub struct RecoveryBook(pub(super) Mutex<BookInner>);

#[derive(Default)]
pub(super) struct BookInner {
    pub(super) generation: u64,
    pub(super) records: Vec<Orphan>,
    pub(super) settled: HashSet<String>,
}

pub(super) fn recovery_book() -> &'static RecoveryBook {
    static BOOK: OnceLock<RecoveryBook> = OnceLock::new();
    BOOK.get_or_init(RecoveryBook::default)
}

use crate::clock::now_secs as unix_now;

/// When this run of Ducky first reached for the VM (unix seconds). A row started before it
/// was started by an earlier run, so no live owner in this run holds it.
pub(super) fn born() -> u64 {
    engine::born()
}

/// The orphans in one `podman ps --format json`: running, carrying Ducky's exact
/// `ducky.chat` label (never a name match), started before `born`, not settled. A VM box, a
/// pod's infra container and a cluster node are not rows; a row with no start time is
/// left alone (unknown is not orphaned).
pub(super) fn orphan_rows(ps: &str, born: u64, settled: &HashSet<String>) -> Result<Vec<Orphan>, String> {
    let mut found: Vec<Orphan> = Vec::new();
    for row in super::super::rows::parse_ps(ps)? {
        let d: Value = serde_json::from_str(&row.detail).unwrap_or_default();
        let text = |key: &str| d[key].as_str().unwrap_or_default().to_string();
        let started = d["started"].as_u64().unwrap_or(0);
        if row.owner_chat.is_empty() || row.state != "running" || d["box"] == true || d["infra"] == true || !text("cluster").is_empty() {
            continue;
        }
        if started == 0 || started >= born || settled.contains(&row.id) {
            continue;
        }
        let (kind, name) = if !text("project").is_empty() {
            ("stack", text("project"))
        } else if !text("pod").is_empty() {
            ("pod", text("pod"))
        } else {
            ("container", row.name.clone())
        };
        let ports = d["ports"].as_array().into_iter().flatten().filter_map(|p| p.as_u64().map(|n| n as u16));
        match found.iter_mut().find(|o| o.kind == kind && o.name == name && o.conv_id == row.owner_chat) {
            Some(orphan) => {
                orphan.ids.push(row.id);
                orphan.containers.push(row.name);
                orphan.ports.extend(ports);
            }
            None => found.push(Orphan {
                kind,
                name,
                conv_id: row.owner_chat,
                image: if kind == "container" { text("image") } else { String::new() },
                ports: ports.collect(),
                ids: vec![row.id],
                containers: vec![row.name],
            }),
        }
    }
    Ok(found)
}

/// [`orphans_in`] one machine.
#[cfg(test)]
pub fn orphans_with(engine: Option<&dyn Engine>, book: &RecoveryBook, born: u64, now: u64) -> RecoveryState {
    orphans_in(&[engine], book, born, now)
}

/// [`orphans`] with everything passed in. Only ready engines are asked (one `podman ps` each);
/// with none, an empty listing that says why the first has nothing to say, and nothing runs.
pub(super) fn orphans_in(engines: &[Option<&dyn Engine>], book: &RecoveryBook, born: u64, now: u64) -> RecoveryState {
    let mut book = book.0.lock().unwrap_or_else(|p| p.into_inner());
    // `--pod`: a pod's containers carry `PodName` only when asked (`rows::PS_ALL`).
    let ps: Vec<String> = ["ps", "--pod", "--format", "json"].map(String::from).to_vec();
    let look = |engine: &Option<&dyn Engine>| quiet_podman(*engine, &ps).and_then(|out| orphan_rows(&String::from_utf8_lossy(&out), born, &book.settled));
    let (seen, silent): (Vec<_>, Vec<_>) = engines.iter().map(look).partition(Result::is_ok);
    let found = match silent.into_iter().next() {
        Some(Err(why)) if seen.is_empty() => Err(why),
        _ => Ok(seen.into_iter().flatten().flatten().collect::<Vec<Orphan>>()),
    };
    match found {
        Err(note) => RecoveryState { orphans: Vec::new(), generation: book.generation, note, at: now },
        Ok(orphans) => {
            if orphans != book.records {
                book.generation += 1;
                book.records = orphans.clone();
            }
            RecoveryState { orphans, generation: book.generation, note: String::new(), at: now }
        }
    }
}

/// The rows an earlier run of Ducky left running with nobody owning them (it crashed, or
/// was closed over a running machine). Asks only a machine that is already up: with the
/// engine off the listing is empty and says so. It never sets up, starts or wakes the VM.
pub fn orphans() -> RecoveryState {
    let every = every_vm();
    let engines: Vec<Option<&dyn Engine>> = every.iter().map(|(_, vm)| Some(vm as &dyn Engine)).collect();
    // None was ever set up here: say that.
    let engines = if engines.is_empty() { vec![None] } else { engines };
    orphans_in(&engines, recovery_book(), born(), unix_now())
}

/// [`recover_in`] one machine.
#[cfg(test)]
pub fn recover_with(engine: Option<&dyn Engine>, book: &RecoveryBook, exists: &dyn Fn(&str) -> bool, action: &str, generation: u64, now: u64) -> Result<Recovered, String> {
    recover_in(&[engine], &|_| engine, book, exists, action, generation, now)
}

/// [`recover`] with everything passed in: `engines` are all there are, `engine_for` the one a
/// chat's containers are in; `exists` says whether a chat is still there.
/// Acts only on the rows the last listing recorded, which all carry Ducky's exact owner
/// label. The only engine calls are `podman stop` and `podman pod stop`: nothing is
/// removed, so containers, their data and every volume stay.
pub(super) fn recover_in<'e>(
    engines: &[Option<&'e dyn Engine>],
    engine_for: &dyn Fn(&str) -> Option<&'e dyn Engine>,
    book: &RecoveryBook,
    exists: &dyn Fn(&str) -> bool,
    action: &str,
    generation: u64,
    now: u64,
) -> Result<Recovered, String> {
    if !RECOVERY_ACTIONS.contains(&action) {
        return Err(format!("'{action}' is not a recovery action (adopt, stop_all or forget); nothing changed."));
    }
    // ponytail: one lock over the stops, so a listing waits for them; clone and re-lock if that wait shows.
    let mut book = book.0.lock().unwrap_or_else(|p| p.into_inner());
    if generation != book.generation {
        return Err("The rows left running changed since the Recovery view loaded; nothing changed. Look again, then retry.".into());
    }
    if action == "stop_all" && !engines.iter().flatten().any(|engine| engine.state() == EngineState::Ready) {
        return Err("Ducky's Linux VM isn't running, so nothing in it is running either; nothing changed.".into());
    }
    let records = std::mem::take(&mut book.records);
    let (mut done, mut left) = (Vec::new(), Vec::new());
    for orphan in records {
        let outcome = match action {
            "adopt" if !exists(&orphan.conv_id) => Err("its chat no longer exists; stop or forget it.".to_string()),
            "stop_all" => {
                let args: Vec<String> = match orphan.kind {
                    "pod" => vec!["pod".into(), "stop".into(), orphan.name.clone()],
                    _ => std::iter::once("stop".to_string()).chain(orphan.containers.iter().cloned()).collect(),
                };
                // A name is never read as a flag.
                if args.iter().any(|a| a.is_empty() || a.starts_with('-')) {
                    Err("that is not a container name.".to_string())
                } else {
                    quiet_podman(engine_for(&orphan.conv_id), &args).map(drop)
                }
            }
            _ => Ok(()), // adopt (the chat exists) and forget: the record goes, the engine is untouched
        };
        match outcome {
            Ok(()) => {
                if action == "adopt" {
                    // A live chat's again: they keep the machine up like its own.
                    engine::adopt(&orphan.ids);
                }
                if action != "stop_all" {
                    book.settled.extend(orphan.ids.iter().cloned());
                }
                done.push(orphan.name);
            }
            Err(why) => {
                left.push((orphan.name.clone(), why));
                book.records.push(orphan);
            }
        }
    }
    if !done.is_empty() {
        book.generation += 1;
    }
    Ok(Recovered { action: action.to_string(), generation: book.generation, done, left, at: now })
}

/// The Recovery view's click, for the rows [`orphans`] last listed (`generation` is that
/// listing's): `adopt` gives each row back to its recorded chat when that chat still
/// exists (it shows under the chat again), `stop_all` stops them and keeps their data,
/// `forget` drops the records and touches nothing in the engine. A stale `generation` or
/// any other action is refused and changes nothing. Blocks while `stop_all` stops rows.
pub fn recover(action: &str, generation: u64) -> Result<Recovered, String> {
    let every = every_vm();
    let engines: Vec<Option<&dyn Engine>> = every.iter().map(|(_, vm)| Some(vm as &dyn Engine)).collect();
    let engine_for = |chat: &str| {
        let machine = machine_of(chat);
        every.iter().find(|(there, _)| *there == machine).map(|(_, vm)| vm as &dyn Engine)
    };
    let exists = |chat: &str| super::super::paths::sandbox_dir_in_place(chat).is_ok_and(|dir| dir.is_dir());
    recover_in(&engines, &engine_for, recovery_book(), &exists, action, generation, unix_now())
}
