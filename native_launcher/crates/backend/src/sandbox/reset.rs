//! Reset in three sizes: restart, clean, start over (`sandbox_reset(action)`).
//!
//! - `preview` answers the three lists and changes nothing.
//! - `restart` stops and starts Ducky's own VM.
//! - `clean` removes images, build cache and stopped containers. Volumes and templates stay.
//! - `start_over` removes everything of the sandbox. It runs only within [`SHOWN_FOR`] of a
//!   preview whose volumes are still the ones there are. After a colon it names what stays:
//!   `start_over:settings,keys` keeps the settings (with the network rules) and the saved keys,
//!   `start_over:` neither; without a colon both stay. Backups always stay.
//!
//! Only what lies in Ducky's own VM or in Ducky's own folders is touched: never Docker Desktop
//! or another WSL distro. The person's click only: `sandbox_reset` is no agent tool. The three
//! actions are tab jobs, read with `sandbox_job`.
#![allow(clippy::disallowed_methods)] // sync code only: `tab` runs it off the async threads

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use super::panel::{refusal, unsupported};
use super::vm::engine::{self, Paths};
use super::vm::uninstall;
use super::vm::{EngineState, Health as _};
use super::volumes::Volume;
use crate::api::Api;
use crate::cli::{self, VmFacts, VmState};

type Fields = Map<String, Value>;

/// How long a shown list of volumes counts.
const SHOWN_FOR: Duration = Duration::from_secs(10 * 60);

/// `podman <args>`: its stdout, or what it said.
type Podman<'a> = &'a dyn Fn(&[&str]) -> Result<String, String>;

/// Podman in Ducky's own VM. A VM that is off fails the call and stays off.
fn podman(args: &[&str]) -> Result<String, String> {
    let e = engine::started().ok_or(super::vm::NO_ENGINE)?;
    let cmd = engine::podman(e.os(), &Paths::this_ducky(), e.machine());
    match engine::run_limited(cmd.command(args), Duration::from_secs(180)) {
        Ok(ran) if ran.ok => Ok(ran.stdout),
        Ok(ran) => Err(ran.stderr.lines().map(str::trim).rfind(|l| !l.is_empty()).unwrap_or("Podman failed").to_string()),
        Err(error) => Err(error.to_string()),
    }
}

// ---------------------------------------------------------------- clean

/// An image or a stopped container.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Thing {
    id: String,
    /// Every name it has; the first one is shown.
    names: Vec<String>,
    bytes: Option<u64>,
}

impl Thing {
    fn shown(&self) -> String {
        self.names.first().cloned().unwrap_or_else(|| self.id.chars().take(12).collect())
    }
}

/// What a clean takes and what it leaves on purpose.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Clean {
    images: Vec<Thing>,
    stopped: Vec<Thing>,
    /// (name, why)
    kept: Vec<(String, String)>,
}

fn rows(said: &str, what: &str) -> Result<Vec<Value>, String> {
    if said.trim().is_empty() {
        return Ok(Vec::new());
    }
    serde_json::from_str(said.trim()).map_err(|e| format!("podman {what}: {e}"))
}

fn names(row: &Value) -> Vec<String> {
    row["Names"].as_array().into_iter().flatten().filter_map(Value::as_str).filter(|n| !n.is_empty()).map(String::from).collect()
}

/// A container Ducky made: by its name or one of its labels.
fn duckys(row: &Value) -> bool {
    names(row).iter().any(|n| n.starts_with("ducky-")) || row["Labels"].as_object().is_some_and(|labels| labels.keys().any(|k| k.starts_with("ducky.")))
}

/// Look what a clean would take. `protect`: the templates' images by name and id.
fn clean_plan(podman: Podman, protect: &BTreeMap<String, String>) -> Result<Clean, String> {
    let mut out = Clean::default();
    let mut in_use: Vec<String> = Vec::new();
    for row in rows(&podman(&["ps", "-a", "--format", "json"])?, "ps")? {
        let state = row["State"].as_str().unwrap_or_default().to_lowercase();
        let ended = matches!(state.as_str(), "exited" | "created" | "stopped" | "dead" | "configured");
        let id = row["Id"].as_str().unwrap_or_default().to_string();
        if ended && duckys(&row) && !id.is_empty() {
            out.stopped.push(Thing { id, names: names(&row), bytes: None });
        } else if let Some(image) = row["ImageID"].as_str() {
            in_use.push(image.trim_start_matches("sha256:").to_string());
        }
    }
    for row in rows(&podman(&["image", "ls", "--format", "json"])?, "image ls")? {
        let Some(id) = row["Id"].as_str().map(|id| id.trim_start_matches("sha256:").to_string()).filter(|id| !id.is_empty()) else { continue };
        // One row per name on some versions: the same image once.
        if let Some(seen) = out.images.iter_mut().find(|i| i.id == id) {
            let more: Vec<String> = names(&row).into_iter().filter(|n| !seen.names.contains(n)).collect();
            seen.names.extend(more);
            continue;
        }
        out.images.push(Thing { id, names: names(&row), bytes: row["Size"].as_u64() });
    }
    // Judged with every name known.
    let plain = |name: &str| {
        let name = name.strip_prefix("localhost/").unwrap_or(name);
        name.strip_suffix(":latest").unwrap_or(name).to_string()
    };
    let why = |image: &Thing| -> Option<String> {
        if let Some(why) = protect.get(&image.id).or_else(|| image.names.iter().find_map(|n| protect.get(n).or_else(|| protect.get(&plain(n))))) {
            return Some(why.clone());
        }
        if image.names.iter().any(|n| super::vm::control::is_box_image(&plain(n))) {
            return Some("Ducky's sandbox image".into());
        }
        in_use.contains(&image.id).then(|| "a running container uses it".to_string())
    };
    let (kept, going): (Vec<Thing>, Vec<Thing>) = std::mem::take(&mut out.images).into_iter().partition(|i| why(i).is_some());
    out.kept = kept.iter().map(|i| (i.shown(), why(i).unwrap_or_default())).collect();
    out.images = going;
    Ok(out)
}

/// Run a clean. Containers first, so their images are free. Never a force and never a word
/// about volumes: Podman keeps a container's volumes when it is removed without `--volumes`.
fn clean_run(podman: Podman, protect: &BTreeMap<String, String>) -> Result<Value, String> {
    let plan = clean_plan(podman, protect)?;
    let (mut removed, mut failed) = (Vec::new(), Vec::new());
    let mut note = |name: String, result: Result<String, String>| match result {
        Ok(_) => removed.push(name),
        Err(why) => failed.push(json!({"name": name, "why": why})),
    };
    for c in &plan.stopped {
        note(c.shown(), podman(&["rm", &c.id]));
    }
    for i in &plan.images {
        let mut args = vec!["image", "rm"];
        let tags: Vec<&str> = i.names.iter().map(String::as_str).filter(|n| !n.starts_with('-')).collect();
        // An image with two names isn't removed by its id: each name goes, the last takes it.
        if tags.is_empty() {
            args.push(&i.id);
        } else {
            args.extend(tags);
        }
        let mut gone = podman(&args);
        // One name can stand for an image of each processor type: the first one took it along.
        let unknown = |said: &Result<String, String>| said.as_ref().is_err_and(|why| why.contains("image not known"));
        if unknown(&gone) {
            gone = podman(&["image", "rm", &i.id]);
            if unknown(&gone) {
                gone = Ok(String::new());
            }
        }
        note(i.shown(), gone);
    }
    // Untagged layers and the cache mounts of builds; a used one stays.
    note("build cache".into(), podman(&["image", "prune", "--force", "--build-cache"]));
    Ok(json!({"ok": failed.is_empty(), "removed": removed, "failed": failed, "kept": kept_json(&plan.kept)}))
}

fn kept_json(kept: &[(String, String)]) -> Vec<Value> {
    kept.iter().map(|(name, why)| json!({"name": name, "why": why})).collect()
}

fn clean_json(plan: &Clean) -> Value {
    let list = |things: &[Thing]| things.iter().map(|t| json!({"name": t.shown(), "bytes": t.bytes})).collect::<Vec<_>>();
    json!({"images": list(&plan.images), "stopped": list(&plan.stopped), "kept": kept_json(&plan.kept),
           "text": format!("Clean removes {}, {} and the build cache. Volumes and templates stay.", count(plan.images.len(), "image"), count(plan.stopped.len(), "stopped container"))})
}

fn count(n: usize, what: &str) -> String {
    format!("{n} {what}{}", if n == 1 { "" } else { "s" })
}

// ---------------------------------------------------------------- start over: the list

/// A volume by the name the person gave it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Vol {
    name: String,
    project: String,
    chat: String,
    engine: String,
    bytes: Option<u64>,
}

/// Every volume there is: the ones Ducky recorded, and the ones only the engine lists.
fn volumes(recorded: &[Volume], in_engine: &[String]) -> Vec<Vol> {
    let mut out: Vec<Vol> = recorded
        .iter()
        .map(|v| Vol { name: v.key.name.clone(), project: v.key.project.clone(), chat: v.key.chat.clone(), engine: v.engine.clone(), bytes: v.size })
        .collect();
    for engine in in_engine {
        if !out.iter().any(|v| v.engine == *engine) {
            // `ducky-vol-<chat>.<project>.<name>`
            let name = engine.rsplit('.').next().unwrap_or(engine).to_string();
            out.push(Vol { name, project: String::new(), chat: String::new(), engine: engine.clone(), bytes: None });
        }
    }
    out.sort_by(|a, b| (&a.name, &a.engine).cmp(&(&b.name, &b.engine)));
    out
}

/// `Start over deletes 3 volumes: db-data, uploads, cache.`
fn volumes_text(all: &[Vol]) -> String {
    if all.is_empty() {
        return "Start over deletes no volume: there is none.".into();
    }
    format!("Start over deletes {}: {}.", count(all.len(), "volume"), all.iter().map(|v| v.name.as_str()).collect::<Vec<_>>().join(", "))
}

/// The volumes the machines say they hold.
fn engine_names(facts: &VmFacts) -> Vec<String> {
    [&facts.machine, &facts.k8s_machine].into_iter().filter_map(|m| m.as_ref().ok()?.as_ref()).flat_map(|vm| vm.volumes.iter().cloned()).collect()
}

/// A stopped machine nobody listed the volumes of: there may be more than Ducky recorded.
fn unlisted(facts: &VmFacts) -> bool {
    let unknown = |vm: &VmState| !vm.running && !vm.noted && !vm.no_disk;
    facts.machine.as_ref().ok().and_then(Option::as_ref).is_some_and(unknown)
}

fn recorded() -> Result<Vec<Volume>, String> {
    let store = super::containers::live_volumes()?;
    Ok(store.chats().iter().flat_map(|chat| store.list(chat)).collect())
}

/// The volumes the person was shown last, by engine name, and when.
static SHOWN: Mutex<Option<(Instant, Vec<String>)>> = Mutex::new(None);

/// Whether `now_there` may go: they were all shown, and not too long ago.
fn agreed(shown: Option<&(Instant, Vec<String>)>, now_there: &[Vol], now: Instant) -> Result<(), String> {
    let Some((_, names)) = shown.filter(|(at, _)| now.saturating_duration_since(*at) < SHOWN_FOR) else {
        return Err("Look at the list of volumes first; nothing was deleted.".into());
    };
    let new: Vec<&str> = now_there.iter().filter(|v| !names.contains(&v.engine)).map(|v| v.name.as_str()).collect();
    if new.is_empty() {
        return Ok(());
    }
    Err(format!("There are volumes that weren't on the list: {}. Look at the list again; nothing was deleted.", new.join(", ")))
}

// ---------------------------------------------------------------- start over: the files

/// What stays.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Keep {
    settings: bool,
    keys: bool,
}

impl Keep {
    /// `action` split into its word and what stays. Nothing said keeps both: a missing word
    /// never deletes a key.
    fn from_action(action: &str) -> (&str, Keep) {
        match action.split_once(':') {
            None => (action, Keep { settings: true, keys: true }),
            Some((word, kept)) => {
                let has = |what: &str| kept.split(',').any(|k| k.trim() == what);
                (word, Keep { settings: has("settings"), keys: has("keys") })
            }
        }
    }
}

/// The sandbox's own files in Ducky's data folder that go, by name: nothing is found by a
/// pattern, so a file nobody named here stays. The backups are never in it.
fn files(data: &Path, keep: Keep) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = ["sandbox-storage.json", "sandbox-storage-usage.json", "sandbox-image-staging", "sandbox-templates"].iter().map(|f| data.join(f)).collect();
    if !keep.settings {
        out.extend(["sandbox-net-rules.json", "sandbox-local-servers.json"].iter().map(|f| data.join(f)));
    }
    if !keep.keys {
        // The list of keys, their sealed values (Windows) and the registries' logins.
        out.extend([data.join("sandbox-keys.json"), data.join("sandbox").join("keys"), data.join("sandbox").join("registry")]);
    }
    out
}

/// Delete `list`; what could not go, by its path.
fn delete(list: &[PathBuf]) -> Vec<String> {
    list.iter()
        .flat_map(|path| match std::fs::symlink_metadata(path) {
            Err(_) => Vec::new(),
            Ok(meta) if meta.is_dir() => super::paths::remove_tree(path),
            Ok(_) => std::fs::remove_file(path).err().map(|e| format!("{}: {e}", path.display())).into_iter().collect(),
        })
        .collect()
}

/// The budgets and the idle time as Ducky ships them.
fn default_settings() -> Value {
    let shipped = |field: &str| match field {
        "sandbox_idle_stop_minutes" => json!(10),
        "sandbox_project_budgets" => json!({}),
        _ => json!(0),
    };
    Value::Object(super::settings::FIELDS.iter().map(|f| (f.to_string(), shipped(f))).collect())
}

// ---------------------------------------------------------------- the actions

/// The three lists. Reads only: a VM that is off stays off, and its images are then unknown.
fn preview() -> Value {
    let facts = cli::read_vm_facts();
    let all = match recorded() {
        Ok(recorded) => volumes(&recorded, &engine_names(&facts)),
        Err(error) => return refusal("unknown", error, Some("Nothing was changed. Close other copies of Ducky, then look again.")),
    };
    *SHOWN.lock().unwrap_or_else(|p| p.into_inner()) = Some((Instant::now(), all.iter().map(|v| v.engine.clone()).collect()));
    let up = engine::started().is_some_and(|e| e.state() == EngineState::Ready);
    let clean = if up {
        clean_plan(&podman, &super::templates::protect()).map(|plan| clean_json(&plan)).unwrap_or_else(|error| json!({"error": error}))
    } else {
        json!({"text": "Clean removes images, stopped containers and the build cache. Volumes and templates stay. The Linux VM is off: it is started for this, and its images are listed then."})
    };
    let (_, blockers) = cli::vm_removal(&facts);
    let templates: Vec<String> = super::templates::Store::this_ducky().all().into_iter().filter(|t| !t.replaced).map(|t| t.name).collect();
    let mut over = json!({
        "text": volumes_text(&all),
        "volumes": all.iter().map(|v| json!({"id": v.engine, "name": v.name, "project": v.project, "chat_id": v.chat, "bytes": v.bytes})).collect::<Vec<_>>(),
        "sandboxes": super::paths::list_sandboxes().len(),
        "templates": templates,
        "stays": ["Backups", "Docker Desktop and your other WSL distros"],
    });
    if unlisted(&facts) {
        over["note"] = "The Linux VM is off and Ducky didn't list its volumes when it stopped: there may be more than these. Start the VM and look again to be sure.".into();
    }
    if let Some(why) = uninstall::refusal(&blockers.agreed()) {
        over["blocked"] = why.into();
    }
    json!({"ok": true, "restart": {"text": "Restart stops the Linux VM and starts it again. Running containers stop; all data stays."}, "clean": clean, "start_over": over})
}

/// One job for all three: two resets never run side by side. The dashboard follows `tab-` jobs.
const JOB: &str = "tab-reset";

fn never_set_up() -> Option<Value> {
    (engine::started().is_none() && !engine::Driver::set_up_before(&engine::PodmanDriver::for_this_ducky()))
        .then(|| refusal("disconnected", "Ducky's Linux VM isn't set up on this PC: there is nothing to reset.".into(), None))
}

fn restart() -> Value {
    let failed = |e: super::vm::VmError| refusal("unknown", e.to_string(), Some("Restart the PC, then start the VM in the Sandbox tab."));
    if let Err(error) = engine::global().stop_for_person() {
        return failed(error);
    }
    match super::vm::vm().wake() {
        Ok(()) => json!({"ok": true, "text": "The Linux VM was stopped and started again."}),
        Err(error) => failed(error),
    }
}

fn clean() -> Value {
    if let Err(error) = super::vm::vm().wake() {
        return refusal("unknown", error.to_string(), Some("Restart the engine first, then clean."));
    }
    // The VM stays up between the calls.
    let _held = engine::global().hold();
    let out = clean_run(&podman, &super::templates::protect()).unwrap_or_else(|error| refusal("unknown", error, Some("Restart the engine, then clean again.")));
    if let Err(why) = super::containers::live_volumes().and_then(|store| let_go(store, &out)) {
        tracing::warn!(%why, "the volumes still name containers a clean removed");
    }
    out
}

/// The containers a clean removed hold no volume any more: without this the volume they had
/// could not be deleted, "in use by" a container that is gone.
fn let_go(store: &super::volumes::Volumes, cleaned: &Value) -> Result<(), String> {
    let chats = store.chats();
    for name in cleaned["removed"].as_array().into_iter().flatten().filter_map(Value::as_str) {
        for chat in &chats {
            store.container_gone(chat, name)?;
        }
    }
    Ok(())
}

/// Everything of the sandbox. Each refusal comes before the first thing is deleted.
fn start_over(api: &Arc<Api>, rt: &tokio::runtime::Handle, keep: Keep) -> Value {
    let facts = cli::read_vm_facts();
    let all = match recorded() {
        Ok(recorded) => volumes(&recorded, &engine_names(&facts)),
        Err(error) => return refusal("unknown", format!("{error}; nothing was deleted."), None),
    };
    let shown = SHOWN.lock().unwrap_or_else(|p| p.into_inner()).take();
    if let Err(why) = agreed(shown.as_ref(), &all, Instant::now()) {
        return refusal("stale", why, None);
    }
    let (w, blockers) = cli::vm_removal(&facts);
    let blockers = blockers.agreed();
    // The plan is made now for its checks: a name or a folder that isn't Ducky's stops here.
    if let Some(why) = uninstall::refusal(&blockers).or_else(|| uninstall::plan(&w).err()) {
        return refusal("unknown", format!("{why} Nothing was deleted."), None);
    }
    let mut left: Vec<String> = Vec::new();
    for row in super::paths::list_sandboxes() {
        let Some(chat) = row["conv_id"].as_str() else { continue };
        match rt.block_on(super::clear(api, chat)) {
            Ok(out) => left.extend(out["could_not_remove"].as_array().into_iter().flatten().filter_map(Value::as_str).map(String::from)),
            Err(error) => left.push(error),
        }
    }
    if engine::started().is_some() {
        // A failed stop is no reason to go on asking: the removal ends the machine itself.
        let _ = engine::global().stop_for_person();
    }
    let removed = match uninstall::remove_everything(&w, &blockers, uninstall::run_program, |dir| std::fs::remove_dir_all(dir)) {
        Ok(removed) => removed,
        Err(why) => return refusal("unknown", format!("The sandboxes are cleared, but the Linux VM stayed: {why}"), Some("Restart the PC, then start over again.")),
    };
    left.extend(removed.failed.iter().cloned());
    if removed.ok() {
        // Its volumes went with it. While it may still be there, their records stay.
        let _ = cli::forget_removed_volumes(&facts, &removed);
        let engines: Vec<String> = all.iter().map(|v| v.engine.clone()).collect();
        if let Err(error) = super::containers::live_volumes().and_then(|store| store.forget(&engines)) {
            left.push(error);
        }
    }
    let mut going = files(&crate::app_data_dir(), keep);
    if !keep.settings {
        let choices = super::paths::os_choices_path();
        going.extend([choices.with_file_name("sandbox-env.json"), choices]);
        if let Err(error) = rt.block_on(super::settings::set_budget(api, &default_settings())) {
            left.push(error);
        }
    }
    if !keep.keys {
        // Before the files: the list says which stored values there are.
        if let Err(error) = super::key_gate::forget_all() {
            going.retain(|path| !path.ends_with("sandbox-keys.json") && !path.ends_with("sandbox/keys"));
            left.push(error);
        }
    }
    left.extend(delete(&going));
    let mut out = json!({"ok": left.is_empty(), "removed": removed.done, "kept": removed.kept, "left": left,
        "text": if left.is_empty() { "Everything of the sandbox is gone. The next sandbox sets it up again." } else { "Not everything could go." }});
    if !left.is_empty() {
        out["error"] = format!("Not everything could go: {}", left.iter().take(3).cloned().collect::<Vec<_>>().join("; ")).into();
        out["fix"] = "Restart the PC, then start over again: it takes what is left.".into();
    }
    if !keep.keys && !cfg!(windows) {
        out["note"] = "The registries' logins are still in this PC's own key store under 'UEFN Ducky registry': no program gets them any more, and you can delete them there.".into();
    }
    out
}

/// The tab's calls; `name` is the panel method.
pub async fn tab(api: Arc<Api>, name: &'static str, args: Fields) -> Value {
    if name != "sandbox_reset" {
        return unsupported(name);
    }
    if let Some(later) = super::platform_notice::later_here("reset") {
        return later;
    }
    let action = args.get("action").and_then(Value::as_str).unwrap_or_default().to_string();
    let rt = tokio::runtime::Handle::current();
    let answer = tokio::task::spawn_blocking(move || {
        let (word, keep) = Keep::from_action(&action);
        match word {
            "preview" => preview(),
            "restart" | "clean" => match never_set_up() {
                Some(no) => no,
                None => super::tab_job(JOB.into(), if word == "restart" { Box::new(restart) } else { Box::new(clean) }),
            },
            "start_over" => super::tab_job(JOB.into(), Box::new(move || start_over(&api, &rt, keep))),
            other => refusal("invalid", format!("Reset knows preview, restart, clean and start_over, not {other:?}; nothing ran."), None),
        }
    });
    answer.await.unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::vm::uninstall::{Blockers, Os, Step};
    use crate::sandbox::volumes::{Kind, State, VolumeKey};
    use std::cell::RefCell;

    const PS: &str = r#"[
        {"Id":"c1","Names":["ducky-shop-db"],"State":"running","ImageID":"sha256:aaaaaaaaaaaaaaaa","Labels":{}},
        {"Id":"c2","Names":["ducky-old"],"State":"exited","ImageID":"bbbbbbbbbbbbbbbb","Labels":{}},
        {"Id":"c3","Names":["shop-web-1"],"State":"exited","ImageID":"bbbbbbbbbbbbbbbb","Labels":{"ducky.chat":"k"}},
        {"Id":"c4","Names":["theirs"],"State":"exited","ImageID":"cccccccccccccccc","Labels":null}
    ]"#;
    const IMAGES: &str = r#"[
        {"Id":"aaaaaaaaaaaaaaaa","Names":["docker.io/library/postgres:17"],"Size":400},
        {"Id":"bbbbbbbbbbbbbbbb","Names":["docker.io/library/node:22","localhost/node:mine"],"Size":300},
        {"Id":"cccccccccccccccc","Names":["docker.io/library/redis:7"],"Size":50},
        {"Id":"dddddddddddddddd","Names":["localhost/ducky-template-1:latest"],"Size":900},
        {"Id":"eeeeeeeeeeeeeeee","Names":null,"Size":10}
    ]"#;

    fn protect() -> BTreeMap<String, String> {
        BTreeMap::from([("ducky-template-1".to_string(), "template \"shop\"".to_string())])
    }

    #[test]
    fn clean_keeps_every_volume() {
        let calls = RefCell::new(Vec::<String>::new());
        let podman = |args: &[&str]| -> Result<String, String> {
            calls.borrow_mut().push(args.join(" "));
            Ok(match args[..2] {
                ["ps", _] => PS.into(),
                ["image", "ls"] => IMAGES.into(),
                _ => String::new(),
            })
        };
        let out = clean_run(&podman, &protect()).unwrap();
        let calls = calls.into_inner();
        assert_eq!(
            calls[2..],
            [
                "rm c2",
                "rm c3",
                "image rm docker.io/library/node:22 localhost/node:mine",
                "image rm eeeeeeeeeeeeeeee",
                "image prune --force --build-cache",
            ]
        );
        for call in &calls {
            assert!(!call.contains("volume") && !call.split(' ').any(|w| w == "-v" || w == "-f"), "{call}");
        }
        assert_eq!(out["ok"], true);
        // The running database's image, the template's, and one of a container that isn't Ducky's.
        let kept: Vec<&str> = out["kept"].as_array().unwrap().iter().filter_map(|k| k["name"].as_str()).collect();
        assert_eq!(kept, ["docker.io/library/postgres:17", "docker.io/library/redis:7", "localhost/ducky-template-1:latest"]);
        let plan = clean_plan(&podman_of(PS, IMAGES), &protect()).unwrap();
        assert_eq!(clean_json(&plan)["text"], "Clean removes 2 images, 2 stopped containers and the build cache. Volumes and templates stay.");
        // A list that can't be read removes nothing.
        assert!(clean_run(&podman_of("oops", IMAGES), &protect()).is_err());
    }

    #[test]
    fn a_cleaned_containers_volume_is_free_and_a_running_ones_is_not() {
        let store = super::super::volumes::Volumes::in_memory();
        store.declare("k", "shop", Kind::Volume, &json!({"db": null}), 1).unwrap();
        for c in ["ducky-old", "ducky-shop-db"] {
            store.mount("k", "shop", "db", c, c, 2).unwrap();
        }
        let out = clean_run(&|args: &[&str]| Ok(match args[..2] {
            ["ps", _] => PS.into(),
            ["image", "ls"] => IMAGES.into(),
            _ => String::new(),
        }), &protect()).unwrap();
        let_go(&store, &out).unwrap();
        let v = store.access("k", "shop", "db").unwrap();
        assert_eq!(v.mounts.iter().chain(&v.dependents).collect::<Vec<_>>(), ["ducky-shop-db", "ducky-shop-db"], "{out}");
    }

    #[test]
    fn an_image_that_went_with_another_is_no_failure() {
        const TWO: &str = r#"[{"Id":"aaaa","Names":["python@sha256:1"]},{"Id":"bbbb","Names":["python@sha256:1"]},{"Id":"cccc","Names":["used:1"]}]"#;
        // `left`: the second image is still there under its id.
        let run = |left: bool| {
            let calls = RefCell::new(Vec::<String>::new());
            let podman = |args: &[&str]| -> Result<String, String> {
                let line = args.join(" ");
                let again = calls.borrow().contains(&line);
                calls.borrow_mut().push(line.clone());
                match line.as_str() {
                    "image ls --format json" => Ok(TWO.into()),
                    "image rm python@sha256:1" if again => Err("Error: python@sha256:1: image not known".into()),
                    "image rm bbbb" if !left => Err("Error: bbbb: image not known".into()),
                    "image rm used:1" => Err("image is in use by a container".into()),
                    _ => Ok(String::new()),
                }
            };
            let out = clean_run(&podman, &BTreeMap::new()).unwrap();
            (out, calls.into_inner().contains(&"image rm bbbb".to_string()))
        };
        for left in [true, false] {
            let (out, by_id) = run(left);
            assert!(by_id);
            assert_eq!(out["failed"], json!([{"name": "used:1", "why": "image is in use by a container"}]), "{out}");
        }
    }

    fn podman_of(ps: &'static str, images: &'static str) -> impl Fn(&[&str]) -> Result<String, String> {
        move |args| match args[0] {
            "ps" => Ok(ps.into()),
            "image" if args[1] == "ls" => Ok(images.into()),
            other => panic!("only looks: {other}"),
        }
    }

    fn volume(chat: &str, name: &str) -> Volume {
        let key = VolumeKey { chat: chat.into(), project: "shop".into(), name: name.into() };
        Volume {
            engine: format!("ducky-vol-{chat}.shop.{name}"),
            key,
            kind: Kind::Volume,
            generation: 1,
            revision: 1,
            mounts: Default::default(),
            dependents: Default::default(),
            last_used: 0,
            size: Some(5),
            state: State::Attached,
            attached_to: Default::default(),
            found: false,
        }
    }

    #[test]
    fn start_over_names_the_volumes_first() {
        let recorded = [volume("a", "uploads"), volume("a", "db-data")];
        // One only the engine knows is named too.
        let all = volumes(&recorded, &["ducky-vol-a.shop.db-data".into(), "ducky-vol-b.blog.cache".into()]);
        assert_eq!(volumes_text(&all), "Start over deletes 3 volumes: cache, db-data, uploads.");
        assert_eq!(volumes_text(&[]), "Start over deletes no volume: there is none.");
        let now = Instant::now();
        assert!(agreed(None, &all, now).unwrap_err().contains("Look at the list"), "never without the list");
        let shown = (now, all.iter().map(|v| v.engine.clone()).collect::<Vec<_>>());
        assert_eq!(agreed(Some(&shown), &all, now), Ok(()));
        assert_eq!(agreed(Some(&shown), &all[..1], now), Ok(()), "one that is gone already is no surprise");
        assert!(agreed(Some(&shown), &all, now + SHOWN_FOR).is_err(), "a list from long ago");
        let more = volumes(&[volume("a", "uploads"), volume("a", "db-data"), volume("c", "orders")], &["ducky-vol-b.blog.cache".into()]);
        let why = agreed(Some(&shown), &more, now).unwrap_err();
        assert!(why.contains("orders") && !why.contains("uploads") && why.contains("nothing was deleted"), "{why}");
        // The refusals stand before the first deletion.
        let source = include_str!("reset.rs");
        let body = &source[source.find("fn start_over(").unwrap()..source.find("/// The tab's calls").unwrap()];
        let first = body.find("super::clear(").unwrap();
        for gate in ["agreed(shown.as_ref()", "uninstall::refusal(&blockers)", "uninstall::plan(&w)"] {
            assert!(body.find(gate).unwrap() < first, "{gate}");
        }
    }

    #[test]
    fn kept_keys_are_still_there() {
        let data = std::env::temp_dir().join(format!("ducky-reset-{}", crate::api::uuid4()));
        let write = || {
            for file in ["sandbox-keys.json", "sandbox/keys/k1", "sandbox/registry/grants/g1", "sandbox-net-rules.json", "sandbox-storage.json", "sandbox-backups/a/b.tar", "ducky.db"] {
                let path = data.join(file);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, "x").unwrap();
            }
        };
        let there = |file: &str| data.join(file).exists();
        write();
        assert_eq!(delete(&files(&data, Keep { settings: false, keys: true })), Vec::<String>::new());
        assert!(there("sandbox-keys.json") && there("sandbox/keys/k1") && there("sandbox/registry/grants/g1"));
        assert!(!there("sandbox-net-rules.json") && !there("sandbox-storage.json"));
        write();
        delete(&files(&data, Keep { settings: true, keys: false }));
        assert!(!there("sandbox-keys.json") && !there("sandbox/keys") && !there("sandbox/registry") && there("sandbox-net-rules.json"));
        // Never the chats' database nor a backup, whatever is kept.
        write();
        delete(&files(&data, Keep { settings: false, keys: false }));
        assert!(there("ducky.db") && there("sandbox-backups/a/b.tar"));
        let _ = std::fs::remove_dir_all(&data);
        // Nothing said keeps both.
        assert_eq!(Keep::from_action("start_over"), ("start_over", Keep { settings: true, keys: true }));
        assert_eq!(Keep::from_action("start_over:settings,keys"), ("start_over", Keep { settings: true, keys: true }));
        assert_eq!(Keep::from_action("start_over:keys"), ("start_over", Keep { settings: false, keys: true }));
        assert_eq!(Keep::from_action("start_over:"), ("start_over", Keep { settings: false, keys: false }));
    }

    #[test]
    fn a_foreign_distro_is_untouched() {
        let vm = |name: &str| Ok(Some(VmState { name: name.into(), running: true, containers: 2, volumes: vec!["ducky-vol-a.shop.db".into()], no_disk: false, noted: false }));
        let facts = |machine| VmFacts {
            os: Os::Windows,
            tools_root: PathBuf::from("C:/Ducky/tools"),
            podman: Some(PathBuf::from("C:/Ducky/tools/podman-6.2.1/usr/bin/podman.exe")),
            app_data: PathBuf::from("C:/Ducky/data"),
            lima_home: PathBuf::from("C:/unused/.ducky-lima"),
            machine,
            k8s_machine: Ok(None),
            backups: Vec::new(),
        };
        // Ducky's own machine is the one thing removed, though it runs and holds data.
        let (w, blockers) = cli::vm_removal(&facts(vm("uefn-ducky-0123456789ab")));
        assert!(uninstall::refusal(&blockers).is_some(), "without the person's yes it stays");
        let mut ran = Vec::new();
        uninstall::remove_everything(
            &w,
            &blockers.agreed(),
            |_, args, _| {
                ran.push(args.join(" "));
                Ok(())
            },
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(ran, ["machine rm -f uefn-ducky-0123456789ab"]);
        assert!(uninstall::plan(&w).unwrap().iter().all(|step| !matches!(step, Step::RemoveDir(dir) if !dir.starts_with("C:/Ducky/data"))));
        // Another name is refused before anything runs, and so is one nobody could read.
        for name in ["docker-desktop", "Ubuntu", "podman-machine-default"] {
            let (w, blockers) = cli::vm_removal(&facts(vm(name)));
            assert_eq!(uninstall::refusal(&blockers.agreed()), None);
            assert!(uninstall::plan(&w).unwrap_err().contains("is not Ducky's machine"), "{name}");
        }
        let (_, unread) = cli::vm_removal(&facts(Err("podman machine inspect: no State".into())));
        assert!(uninstall::refusal(&unread.agreed()).is_some());
        assert_eq!(uninstall::refusal(&Blockers::default().agreed()), None);
        // Nothing here speaks to WSL as a whole.
        let code = include_str!("reset.rs").split("#[cfg(test)]\nmod tests").next().unwrap();
        for word in ["--shutdown", "--unregister", "wsl_exe"] {
            assert!(!code.contains(word), "{word}");
        }
    }

    #[test]
    fn the_shipped_settings_are_valid() {
        let checked = super::super::settings::checked(&default_settings()).unwrap();
        assert_eq!(checked.len(), super::super::settings::FIELDS.len());
    }
}
