//! Which sandboxes have a Linux machine of their own (off until turned on).
//!
//! The choice is a file in the machine's own folder (`<Ducky's data>/machines/<chat>/chosen`),
//! which the walls deny to every sandbox. So the folder says it all: a machine left over by a
//! crash or a deleted chat is found again by it, and one that is removed takes its choice along.
//!
//! Only the person switches. A switch moves nothing: it is refused while the chat has containers,
//! stacks or volumes in the machine it would leave, and while Ducky can't look. A machine with
//! saved data goes only with the person's yes.

#![allow(clippy::disallowed_methods)] // sync code only: async callers wrap it in spawn_blocking

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{json, Map, Value};

use super::panel::refusal;
use super::vm::engine::{self, Driver, Os};
use super::vm::{self, Commands, EngineState, Health, JobSpec, Machine, OperationKey, OwnerKey, Vm};
use crate::api::Api;
use crate::cli::OwnRemoval;

type Fields = Map<String, Value>;

/// In a machine's folder: the person chose it for its chat.
const CHOSEN: &str = "chosen";
/// In a machine's folder: its chat was deleted and it stayed. The chat's title and what is in it.
const LEFT: &str = "left.json";
/// Each takes memory while it runs and disk for good.
const MOST: usize = 3;

/// What the switch gives. On Windows never more than WSL does.
const ON_WINDOWS: &str = "Its own containers, disk and users. WSL shares one kernel between all Linux machines on this PC, so the kernel is not its own. The Kubernetes cluster stays shared.";
const ON_LIMA: &str = "Its own Linux with its own kernel, containers, disk and users. The Kubernetes cluster stays shared.";
const MOVE_IT: &str = "In the Sandbox tab export the project to a file and delete it there, then switch and import the file.";

fn text(os: Os) -> &'static str {
    if os == Os::Windows { ON_WINDOWS } else { ON_LIMA }
}

/// One switch or removal at a time.
static TURN: Mutex<()> = Mutex::new(());

/// The person chose a machine of its own for `chat`. One look for a file.
pub fn chosen(chat: &str) -> bool {
    chosen_in(&crate::app_data_dir(), chat)
}

fn chosen_in(app_data: &Path, chat: &str) -> bool {
    Machine::own(chat).is_some_and(|machine| machine.root(app_data).join(CHOSEN).is_file())
}

/// Keeps or drops the choice; the machine itself stays as it is.
fn choose_in(app_data: &Path, chat: &str, own: bool) -> Result<(), String> {
    let machine = Machine::own(chat).ok_or_else(|| format!("'{chat}' is not a sandbox's id."))?;
    let (root, failed) = (machine.root(app_data), |e: std::io::Error| format!("The choice could not be saved: {e}"));
    if own {
        std::fs::create_dir_all(&root).map_err(failed)?;
        return std::fs::write(root.join(CHOSEN), "").map_err(failed);
    }
    match std::fs::remove_file(root.join(CHOSEN)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(failed(e)),
        _ => Ok(()),
    }
}

/// `{own, text, left}`: the choice, what it means here, and the machines deleted chats left.
fn shown_in(app_data: &Path, chat: &str, os: Os) -> Value {
    let left: Vec<Value> = engine::own_machines_in(app_data)
        .iter()
        .filter_map(|machine| {
            let note: Value = serde_json::from_slice(&std::fs::read(machine.root(app_data).join(LEFT)).ok()?).ok()?;
            Some(json!({"chat_id": machine.chat()?, "title": note["title"], "volumes": note["volumes"], "why": note["why"]}))
        })
        .collect();
    json!({"ok": true, "own": chosen_in(app_data, chat), "text": text(os), "left": left})
}

// ---------------------------------------------------------------- what a chat has in a machine

/// What a look into the machine a chat would leave found.
#[derive(Debug, PartialEq, Eq)]
enum Look {
    /// These, by the names a person gave; none: it is free to go.
    Holds(Vec<String>),
    /// The machine is off: nobody can say.
    Asleep,
}

/// `ducky-<mark>-shop` as `shop`: stacks and pods carry their chat's mark.
fn plain(name: &str) -> &str {
    name.strip_prefix("ducky-").and_then(|rest| rest.split_once('-')).map_or(name, |(_, own)| own)
}

/// The containers, stacks, pods and volumes of `chat` in `podman ps -a` and `podman volume ls`
/// answers. Its box and Ducky's helpers are none: they are made again where they are needed.
fn holds(chat: &str, ps: &str, volumes: &str, pods: &[(String, String)]) -> Result<Vec<String>, String> {
    let rows = |what: &str, json: &str| serde_json::from_str::<Option<Vec<Value>>>(json.trim()).map(Option::unwrap_or_default).map_err(|e| format!("podman {what}: {e}"));
    let mut found = BTreeSet::new();
    for row in rows("ps", ps)? {
        let label = |key: &str| row["Labels"][key].as_str().unwrap_or_default();
        let pod = row["PodName"].as_str().unwrap_or_default();
        let ours = label("ducky.chat") == chat || pods.iter().any(|(name, owner)| !pod.is_empty() && name == pod && owner == chat);
        if !ours || !label("ducky.box").is_empty() {
            continue;
        }
        let named = [label("ducky.container"), plain(label("com.docker.compose.project")), plain(pod), row["Names"][0].as_str().unwrap_or("a container")];
        found.extend(named.into_iter().find(|name| !name.is_empty()).map(String::from));
    }
    // As `volumes::engine_name` writes the chat's part.
    let mine = format!("ducky-vol-{}.", chat.to_lowercase().replace('_', "-"));
    for row in rows("volume ls", volumes)? {
        let name = row["Name"].as_str().unwrap_or_default();
        if row["Labels"]["ducky.chat"] == chat || name.starts_with(&mine) {
            found.insert(name.strip_prefix(&mine).and_then(|rest| rest.split_once('.')).map_or(name, |(_, own)| own).to_string());
        }
    }
    Ok(found.into_iter().collect())
}

/// A machine that is off: `recorded` names the chat's volumes Ducky wrote down. A sandbox that
/// was never opened has nothing anywhere.
fn asleep(recorded: Vec<String>, opened: bool) -> Look {
    if recorded.is_empty() && opened { Look::Asleep } else { Look::Holds(recorded) }
}

fn podman(vm: &Vm, args: &[&str]) -> Result<String, String> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let op = OperationKey(format!("own-machine:{}", SEQ.fetch_add(1, Ordering::Relaxed)));
    let job = JobSpec { program: "podman".into(), args: args.iter().map(|arg| arg.to_string()).collect(), cwd: None, env: Vec::new(), timeout: engine::CALL_LIMIT };
    let ran = vm.run_awake(&op, &OwnerKey::new("ducky", "own-machine"), &job).map_err(|e| e.to_string())?;
    if ran.exit_code == 0 {
        return Ok(String::from_utf8_lossy(&ran.stdout).into_owned());
    }
    Err(format!("podman {}: {}", args[0], String::from_utf8_lossy(&ran.stderr).trim()))
}

/// What `chat` has in `from`. Wakes nothing.
fn look(from: &Machine, chat: &str) -> Result<Look, String> {
    let there = match from {
        Machine::Shared => vm::production().is_some(),
        own => engine::PodmanDriver::for_machine(own).set_up_before(),
    };
    if !there {
        return Ok(Look::Holds(Vec::new()));
    }
    let machine = vm::vm_of(from);
    // The engine's own word: one that isn't there has nothing, and is not just asleep (`Vm::state`).
    match machine.engine().state() {
        EngineState::Absent => Ok(Look::Holds(Vec::new())),
        EngineState::Ready => {
            let pods = vm::kube_play::pod_owners(&vm::kube_play::runtime_dir());
            let (ps, volumes) = (podman(&machine, &["ps", "-a", "--pod", "--format", "json"])?, podman(&machine, &["volume", "ls", "--format", "json"])?);
            holds(chat, &ps, &volumes, &pods).map(Look::Holds)
        }
        _ => Ok(asleep(super::containers::live_volumes()?.list(chat).into_iter().map(|volume| volume.key.name).collect(), super::paths::exists(chat))),
    }
}

// ---------------------------------------------------------------- the switch

/// Why `chat` can't switch to `own` now: too many machines, its things in the one it would leave,
/// or nobody can look. The answer is the refusal to show.
fn may_switch(app_data: &Path, chat: &str, own: bool, looked: Result<Look, String>) -> Result<(), Value> {
    let others = engine::own_machines_in(app_data).iter().filter(|machine| machine.chat() != Some(chat)).count();
    if own && others >= MOST {
        return Err(refusal("limit", format!("{others} Linux machines of their own are there already, and Ducky makes no more than {MOST}. Nothing was changed."), Some("Switch another sandbox back to the shared machine first, or remove one a deleted chat left.")));
    }
    let place = if own { "the shared machine" } else { "its own machine" };
    match looked {
        Ok(Look::Holds(names)) if names.is_empty() => Ok(()),
        Ok(Look::Holds(names)) => {
            let (listed, are) = match names.as_slice() {
                [one] => (one.clone(), "is"),
                [first @ .., last] => (format!("{} and {last}", first.join(", ")), "are"),
                [] => return Ok(()),
            };
            Err(refusal("conflict", format!("{listed} {are} in {place}. Export the project first, then switch."), Some(MOVE_IT)))
        }
        Ok(Look::Asleep) => Err(refusal("asleep", format!("Ducky can't look what this sandbox has in {place} while it is off. Nothing was changed."), Some("Start the Linux VM or run something in this sandbox, then switch."))),
        Err(why) => Err(refusal("unknown", format!("Ducky could not look into {place}: {why}. Nothing was changed."), Some("Try again."))),
    }
}

// ponytail: a container an agent starts between the look and the switch stays in the machine that
// was left; hold the chat's jobs for that moment if it ever shows.
fn set(chat: &str, own: bool) -> Value {
    let app_data = crate::app_data_dir();
    let _turn = TURN.lock().unwrap_or_else(|p| p.into_inner());
    let Some(mine) = Machine::own(chat) else { return refusal("invalid", "Name the sandbox (chat_id); nothing was changed.".into(), None) };
    if chosen_in(&app_data, chat) == own {
        return shown_in(&app_data, chat, Os::current());
    }
    let from = if own { Machine::Shared } else { mine };
    if let Err(no) = may_switch(&app_data, chat, own, look(&from, chat)) {
        return no;
    }
    if own {
        // While it is still the shared machine's: a stack in its own could not reach them.
        if let Ok(sandbox) = super::paths::sandbox_dir(chat, false) {
            super::teardown::leave_networks_in(&sandbox, chat, vm::production);
        }
    }
    if let Err(why) = choose_in(&app_data, chat, own) {
        return refusal("unknown", why, None);
    }
    if own {
        // Its box there is empty of anything that lasts: `work` is a folder on the PC.
        if vm::production().is_some_and(|engine| engine.state() == EngineState::Ready) {
            let _ = vm::guest::remove_box(vm::vm().as_ref(), chat);
        }
    } else {
        remove_later(chat, false);
    }
    shown_in(&app_data, chat, Os::current())
}

// ---------------------------------------------------------------- the end of a machine

/// Removes `chat`'s own machine off the caller's thread; the Activity page shows how it went.
fn remove_later(chat: &str, yes: bool) -> Value {
    let id = chat.to_string();
    super::tab_job(format!("tab-own-machine-{chat}"), Box::new(move || match remove_now(&id, yes) {
        OwnRemoval::Gone(_) => json!({"ok": true}),
        OwnRemoval::Kept(_, why) => refusal("conflict", format!("The sandbox's own machine stays: {why}."), None),
    }))
}

/// Blocks: stops the machine, removes it, its folder and the records of its volumes.
fn remove_now(chat: &str, yes: bool) -> OwnRemoval {
    let _turn = TURN.lock().unwrap_or_else(|p| p.into_inner());
    let app_data = crate::app_data_dir();
    let Some(machine) = Machine::own(chat) else { return OwnRemoval::Gone(Vec::new()) };
    if !machine.root(&app_data).is_dir() {
        return OwnRemoval::Gone(Vec::new());
    }
    let note = left_note(&app_data, chat);
    let gone = crate::cli::remove_own_machine(&machine, yes, || vm::retire(&machine).map_err(|e| e.to_string()));
    note_again(&app_data, chat, note.as_ref(), &gone);
    if let OwnRemoval::Gone(volumes) = &gone {
        let forgot = super::containers::live_volumes().and_then(|store| {
            let mut volumes = volumes.clone();
            if yes {
                // A deleted chat's: all it ever saved was in there, also what an off machine couldn't list.
                volumes.extend(store.list(chat).into_iter().map(|volume| volume.engine));
            }
            store.forget(&volumes)
        });
        if let Err(why) = forgot {
            tracing::warn!(%why, "the volumes of a removed machine are still listed");
        }
    }
    gone
}

/// `chat` was deleted: its machine goes with it, unless it holds saved data or nobody can tell.
/// Then it stays under the chat's `title` and is listed until the person removes it. Blocks.
pub fn chat_deleted(chat: &str, title: &str) {
    let app_data = crate::app_data_dir();
    if !Machine::own(chat).is_some_and(|machine| machine.root(&app_data).is_dir()) {
        return;
    }
    let note = |volumes: &[String], why: &str| {
        if let Err(error) = leave_in(&app_data, chat, title, volumes, why) {
            tracing::warn!(%error, chat, "a deleted chat's machine could not be noted");
        }
    };
    // First, so a Ducky that ends before the removal does still lists it. The note goes with the folder.
    note(&[], "Ducky has not finished removing it");
    if let OwnRemoval::Kept(volumes, why) = remove_now(chat, false) {
        note(&volumes, &why);
    }
}

/// The note of a deleted chat's machine, read before a removal that may take it along.
fn left_note(app_data: &Path, chat: &str) -> Option<Value> {
    let machine = Machine::own(chat)?;
    serde_json::from_slice(&std::fs::read(machine.root(app_data).join(LEFT)).ok()?).ok()
}

/// A removal that stopped half-way (Windows still holds a file of the machine a moment after it
/// is gone) may have deleted the note with part of the folder. A deleted chat's machine that stays
/// is noted again, so it is still listed and the person's next remove can finish it.
fn note_again(app_data: &Path, chat: &str, note: Option<&Value>, gone: &OwnRemoval) {
    let (Some(note), OwnRemoval::Kept(volumes, why)) = (note, gone) else { return };
    if !Machine::own(chat).is_some_and(|machine| machine.root(app_data).is_dir()) {
        return;
    }
    if let Err(error) = leave_in(app_data, chat, note["title"].as_str().unwrap_or_default(), volumes, why) {
        tracing::warn!(%error, chat, "a deleted chat's machine that stayed could not be noted again");
    }
}

fn leave_in(app_data: &Path, chat: &str, title: &str, volumes: &[String], why: &str) -> std::io::Result<()> {
    let Some(machine) = Machine::own(chat) else { return Ok(()) };
    let volumes: Vec<&str> = volumes.iter().map(|name| name.rsplit_once('.').map_or(name.as_str(), |(_, own)| own)).collect();
    std::fs::write(machine.root(app_data).join(LEFT), json!({"title": title, "volumes": volumes, "why": why}).to_string())
}

/// The person's yes to a machine a deleted chat left. One that is in use is switched off instead.
fn remove(chat: &str) -> Value {
    let Some(machine) = Machine::own(chat) else { return refusal("invalid", "Name the machine's sandbox (chat_id); nothing was removed.".into(), None) };
    if !machine.root(&crate::app_data_dir()).join(LEFT).is_file() {
        return refusal("conflict", "This machine belongs to a sandbox that is still there; nothing was removed.".into(), Some("Switch Own machine off in that sandbox."));
    }
    remove_later(chat, true)
}

// ---------------------------------------------------------------- the calls

/// `sandbox_own_machine(action, chat_id, own)`: `get`, `set` or `remove`. The tab's calls: the
/// person's own clicks.
pub async fn tab(_api: Arc<Api>, _name: &'static str, args: Fields) -> Value {
    tokio::task::spawn_blocking(move || {
        let said = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or_default().trim();
        let chat = said("chat_id");
        match (said("action"), args.get("own").and_then(Value::as_bool)) {
            ("get", _) => shown_in(&crate::app_data_dir(), chat, Os::current()),
            ("set", Some(own)) => set(chat, own),
            ("set", None) => refusal("invalid", "Say own: true or false; nothing was changed.".into(), None),
            ("remove", _) => remove(chat),
            (other, _) => refusal("invalid", format!("'{other}' is not get, set or remove; nothing was changed."), None),
        }
    })
    .await
    .unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
}

/// `own_machine: true` on an agent's `sandbox_open` answer when the person chose one. Agents only
/// read it: there is no agent call that switches.
pub fn with_choice(mut out: Value, own: bool) -> Value {
    if own && out["ok"] == true {
        out["own_machine"] = json!(true);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("ducky-own-machine-{name}-{}", crate::api::uuid4()))
    }

    fn said(refused: Result<(), Value>) -> (String, String) {
        let refused = refused.unwrap_err();
        assert_eq!(refused["ok"], false);
        (refused["code"].as_str().unwrap().into(), refused["error"].as_str().unwrap().into())
    }

    #[test]
    fn a_chat_has_the_shared_machine_until_the_person_chooses() {
        let data = scratch("choice");
        assert!(!chosen_in(&data, "chat-a") && !data.exists(), "a look writes nothing");
        choose_in(&data, "chat-a", true).unwrap();
        assert!(chosen_in(&data, "chat-a") && !chosen_in(&data, "chat-b"));
        assert_eq!(shown_in(&data, "chat-a", Os::Linux)["own"], true);
        choose_in(&data, "chat-a", false).unwrap();
        choose_in(&data, "chat-a", false).unwrap();
        assert!(!chosen_in(&data, "chat-a"));
        for bad in ["", "..", "a/b"] {
            assert!(!chosen_in(&data, bad) && choose_in(&data, bad, true).is_err(), "{bad:?}");
        }
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn windows_is_never_promised_a_kernel_of_its_own() {
        let data = scratch("text");
        let text = |os| shown_in(&data, "chat-a", os)["text"].as_str().unwrap().to_string();
        assert!(text(Os::Windows).contains("WSL shares one kernel between all Linux machines") && !text(Os::Windows).contains("its own kernel"));
        for os in [Os::Linux, Os::MacOs] {
            assert!(text(os).contains("its own kernel"), "{os:?}");
        }
        assert!([Os::Windows, Os::Linux].iter().all(|os| text(*os).contains("Kubernetes cluster stays shared")));
    }

    const PS: &str = r#"[
        {"Names":["ducky-chat-a-notes"],"State":"exited","PodName":"","Labels":{"ducky.chat":"chat-a","ducky.container":"notes"}},
        {"Names":["ducky-1a2b3c4d-shop-web-1"],"State":"running","PodName":"","Labels":{"ducky.chat":"chat-a","com.docker.compose.project":"ducky-1a2b3c4d-shop"}},
        {"Names":["ducky-1a2b3c4d-shop-db-1"],"State":"running","PodName":"","Labels":{"ducky.chat":"chat-a","com.docker.compose.project":"ducky-1a2b3c4d-shop"}},
        {"Names":["ducky-1a2b3c4d-site-web"],"State":"running","PodName":"ducky-1a2b3c4d-site","Labels":null},
        {"Names":["ducky-chat-a"],"State":"running","PodName":"","Labels":{"ducky.chat":"chat-a","ducky.box":"1"}},
        {"Names":["api"],"State":"running","PodName":"","Labels":{"ducky.chat":"chat-b"}}]"#;
    const VOLUMES: &str = r#"[{"Name":"ducky-vol-chat-a.shop.shop_db","Labels":{}},{"Name":"ducky-vol-chat-ab.shop.other","Labels":{"ducky.chat":"chat-ab"}},{"Name":"ducky-sync-1","Labels":{"ducky.chat":"chat-a"}}]"#;

    #[test]
    fn a_look_names_the_chats_own_things_as_the_person_does() {
        let pods = [("ducky-1a2b3c4d-site".to_string(), "chat-a".to_string())];
        assert_eq!(holds("chat-a", PS, VOLUMES, &pods).unwrap(), ["ducky-sync-1", "notes", "shop", "shop_db", "site"], "each once; no box, no other chat's");
        assert_eq!(holds("chat-c", PS, VOLUMES, &pods), Ok(Vec::new()));
        assert_eq!(holds("chat-a", "null", "[]", &[]), Ok(Vec::new()));
        assert!(holds("chat-a", "", "[]", &[]).is_err(), "a cut-off answer is no empty machine");
        assert!(holds("chat-a", "[]", "[{", &[]).is_err());
    }

    #[test]
    fn a_switch_is_refused_while_things_are_in_the_machine_it_leaves() {
        let data = scratch("switch");
        let holding = |names: &[&str]| Ok(Look::Holds(names.iter().map(|name| name.to_string()).collect()));
        assert_eq!(may_switch(&data, "chat-a", true, holding(&[])), Ok(()));
        let one = said(may_switch(&data, "chat-a", true, holding(&["shop_db"])));
        assert_eq!(one, ("conflict".into(), "shop_db is in the shared machine. Export the project first, then switch.".into()));
        let back = said(may_switch(&data, "chat-a", false, holding(&["notes", "shop", "shop_db"])));
        assert_eq!(back.1, "notes, shop and shop_db are in its own machine. Export the project first, then switch.");
        // Not known is no yes.
        assert_eq!(said(may_switch(&data, "chat-a", true, Ok(Look::Asleep))).0, "asleep");
        assert!(said(may_switch(&data, "chat-a", true, Err("timed out".into()))).1.contains("timed out"));
        // Off: what Ducky wrote down counts, and a sandbox nobody opened has nothing anywhere.
        assert_eq!(asleep(vec!["shop_db".into()], true), Look::Holds(vec!["shop_db".into()]));
        assert_eq!(asleep(Vec::new(), true), Look::Asleep);
        assert_eq!(asleep(Vec::new(), false), Look::Holds(Vec::new()));
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn there_are_three_machines_of_their_own_at_most() {
        let data = scratch("most");
        let free = || Ok(Look::Holds(Vec::new()));
        for chat in ["chat-a", "chat-b", "chat-c"] {
            assert_eq!(may_switch(&data, chat, true, free()), Ok(()));
            choose_in(&data, chat, true).unwrap();
        }
        let (code, why) = said(may_switch(&data, "chat-d", true, free()));
        assert!(code == "limit" && why.contains("no more than 3"), "{why}");
        assert_eq!(may_switch(&data, "chat-a", false, free()), Ok(()), "back is always open");
        // One that stayed after its chat counts too: it takes disk.
        choose_in(&data, "chat-a", false).unwrap();
        assert!(may_switch(&data, "chat-d", true, free()).is_err());
        std::fs::remove_dir_all(data.join("machines").join("chat-a")).unwrap();
        assert_eq!(may_switch(&data, "chat-d", true, free()), Ok(()));
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn a_machine_a_deleted_chat_left_is_listed_by_the_chats_title() {
        let data = scratch("left");
        choose_in(&data, "chat-a", true).unwrap();
        assert_eq!(shown_in(&data, "chat-b", Os::Linux)["left"], json!([]), "a living chat's machine is not left over");
        leave_in(&data, "chat-a", "My shop", &["ducky-vol-chat-a.shop.shop_db".into()], "it holds saved data").unwrap();
        assert_eq!(shown_in(&data, "chat-b", Os::Linux)["left"], json!([{"chat_id": "chat-a", "title": "My shop", "volumes": ["shop_db"], "why": "it holds saved data"}]));
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn a_removal_that_stops_half_way_leaves_the_machine_listed() {
        let data = scratch("half");
        std::fs::create_dir_all(data.join("machines").join("chat-a")).unwrap();
        leave_in(&data, "chat-a", "My shop", &[], "Ducky has not finished removing it").unwrap();
        let note = left_note(&data, "chat-a");
        assert_eq!(note.as_ref().map(|note| note["title"].clone()), Some(json!("My shop")));
        // The folder's delete took the note and stopped at a file Windows still held.
        std::fs::remove_file(data.join("machines").join("chat-a").join(LEFT)).unwrap();
        let why = "The process cannot access the file because it is being used by another process";
        note_again(&data, "chat-a", note.as_ref(), &OwnRemoval::Kept(Vec::new(), why.into()));
        assert_eq!(shown_in(&data, "chat-b", Os::Windows)["left"], json!([{"chat_id": "chat-a", "title": "My shop", "volumes": [], "why": why}]));
        // Gone, or never a deleted chat's: nothing is written, and no folder made.
        std::fs::remove_dir_all(data.join("machines").join("chat-a")).unwrap();
        note_again(&data, "chat-a", note.as_ref(), &OwnRemoval::Kept(Vec::new(), why.into()));
        assert!(!data.join("machines").join("chat-a").exists());
        std::fs::create_dir_all(data.join("machines").join("chat-b")).unwrap();
        note_again(&data, "chat-b", None, &OwnRemoval::Kept(Vec::new(), why.into()));
        note_again(&data, "chat-b", note.as_ref(), &OwnRemoval::Gone(Vec::new()));
        assert_eq!(shown_in(&data, "chat-c", Os::Windows)["left"], json!([]));
        let _ = std::fs::remove_dir_all(&data);
    }

    /// The files under `sandbox/` that may name the shared machine themselves, and why.
    const SHARED_BY_NATURE: &[(&str, &str)] = &[
        ("check.rs", "the set-up check is about the PC"),
        ("engine_door.rs", "the person's own tools name no chat"),
        ("health_watch.rs", "the engine card and the address block of the shared machine"),
        ("hub_search.rs", "a search names no chat"),
        ("mod.rs", "the engine at Ducky's start"),
        ("models.rs", "one set of local models for all chats"),
        ("overview.rs", "the engine bar and its updates"),
        ("own_distro.rs", "the person's distro is no chat's"),
        ("own_machine.rs", "what a chat has in the shared machine it leaves"),
        ("place.rs", "where the shared machine's disk is"),
        ("reset.rs", "a reset is the shared machine's"),
        ("row_jobs.rs", "the engine's Start button and the walls level of the PC"),
        ("tab/settings.rs", "whether this PC has the VM"),
        ("tools.rs", "the one cluster is in the shared machine"),
        ("vm.rs", "defines them"),
        ("vm/cluster/host.rs", "the one cluster is in the shared machine"),
        ("vm/engine.rs", "defines them"),
        ("vm/engine/driver.rs", "defines them"),
        ("vm/idle.rs", "the shared machine's watch"),
        ("vm/memory_back.rs", "the shared machine is one of those it asks"),
        ("vm/networks.rs", "sandboxes share networks in the shared machine only"),
        ("vm/snapshot.rs", "a copy of the shared machine's disk"),
        ("vm_disk.rs", "the size of the shared machine's disk"),
        ("walls/level.rs", "the walls level is the PC's"),
    ];
    const SHARED_CALLS: [&str; 8] =
        ["vm::vm()", "super::vm()", "vm::production()", "super::production()", "engine::global()", "engine::started()", "Paths::this_ducky()", "for_this_ducky()"];

    /// The shared machine's calls in a source's shipped lines: (line, call).
    fn shared_calls(source: &str) -> Vec<(usize, &'static str)> {
        let shipped = source.lines().take_while(|line| !matches!(line.trim_end(), "mod tests {" | "mod production_tests {"));
        let code = shipped.enumerate().filter(|(_, line)| !line.trim_start().starts_with("//"));
        code.filter_map(|(at, line)| Some((at + 1, SHARED_CALLS.into_iter().find(|call| line.contains(call))?))).collect()
    }

    #[test]
    fn a_shared_call_is_found_in_shipped_code_only() {
        let source = "// vm::vm()\nfn a() {\n    vm::production();\n}\nmod tests {\n    vm::vm();\n}\n";
        assert_eq!(shared_calls(source), [(3, "vm::production()")]);
        assert!(shared_calls("vm::production_for(chat); vm::vm_of(&machine);").is_empty());
    }

    #[test]
    fn a_call_that_knows_its_chat_asks_for_the_chats_machine() {
        fn walk(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.ends_with("tests") {
                    continue;
                }
                if path.is_dir() {
                    walk(&path, out);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    out.push(path);
                }
            }
        }
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src").join("sandbox");
        let (mut files, mut wrong, mut used) = (Vec::new(), Vec::new(), BTreeSet::new());
        walk(&root, &mut files);
        for file in files {
            let name = file.strip_prefix(&root).unwrap().to_string_lossy().replace('\\', "/");
            for (line, call) in shared_calls(&std::fs::read_to_string(&file).unwrap()) {
                if SHARED_BY_NATURE.iter().any(|(allowed, _)| *allowed == name) {
                    used.insert(name.clone());
                } else {
                    wrong.push(format!("{name}:{line} {call}"));
                }
            }
        }
        assert!(
            wrong.is_empty(),
            "these ask the shared machine, and a chat may have its own. With a chat: vm::machine_of(chat), vm::production_for(chat). With a machine: vm::vm_of, vm::production_of, engine::Paths::of. For all: vm::every_vm(). Shared by nature: add the file and its reason to SHARED_BY_NATURE. {wrong:#?}"
        );
        let stale: Vec<&str> = SHARED_BY_NATURE.iter().map(|(name, _)| *name).filter(|name| !used.contains(*name)).collect();
        assert!(stale.is_empty(), "no longer name the shared machine; take them off SHARED_BY_NATURE: {stale:?}");
    }

    #[test]
    fn an_agent_reads_the_choice_where_it_opens_its_sandbox() {
        assert_eq!(with_choice(json!({"ok": true}), true), json!({"ok": true, "own_machine": true}));
        assert_eq!(with_choice(json!({"ok": true}), false), json!({"ok": true}));
        assert_eq!(with_choice(json!({"ok": false}), true), json!({"ok": false}));
        assert!(!crate::tools::CONTRACT.contains_key("sandbox_own_machine"), "the switch is the person's");
    }
}
