//! Starts the chosen projects when Ducky starts. None is chosen until the person picks one.
//!
//! [`start`] only sets a timer: a minute later each chosen project gets its Start
//! (`vm::stacks::stack_action`, the tab's own), one after another, with the VM held awake until
//! the last one is done. A failure is an event on that project, never a popup, and the next one
//! still starts. A project whose stack was taken down leaves the list.

#![allow(clippy::disallowed_methods)] // sync file code: the async callers wrap it in spawn_blocking

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use super::events::{self, Draft};
use super::panel::refusal;
use super::{tools, vm};
use crate::api::Api;

type Fields = Map<String, Value>;

/// Ducky's own start comes first.
const WAIT: Duration = Duration::from_secs(60);

/// One chosen project: its compose project name and the chat that owns it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Chosen {
    chat: String,
    project: String,
}

/// A project there is: what can be chosen.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Known {
    chat: String,
    project: String,
    /// The stack's own name, as the person knows it.
    name: String,
}

#[derive(Default, Serialize, Deserialize)]
struct Saved {
    #[serde(default)]
    projects: Vec<Chosen>,
}

fn path() -> PathBuf {
    crate::app_data_dir().join("sandbox-autostart.json")
}

static FILE: Mutex<()> = Mutex::new(());

fn locked() -> MutexGuard<'static, ()> {
    FILE.lock().unwrap_or_else(|poison| poison.into_inner())
}

fn read(path: &Path) -> Result<Vec<Chosen>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str::<Saved>(&text).map(|saved| saved.projects).map_err(|e| format!("The list of projects to start is damaged: {e}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(format!("The list of projects to start can't be read: {e}")),
    }
}

fn write(path: &Path, projects: Vec<Chosen>) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(&Saved { projects }).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())
}

/// The chosen projects that still exist; the others are taken off the saved list.
fn chosen(path: &Path, known: &[Known]) -> Result<Vec<Chosen>, String> {
    let _held = locked();
    let all = read(path)?;
    let there: Vec<Chosen> = all.iter().filter(|c| known.iter().any(|k| k.chat == c.chat && k.project == c.project)).cloned().collect();
    if there.len() != all.len() {
        write(path, there.clone())?;
    }
    Ok(there)
}

/// Every stack there is, from the stacks' own ledger. An unreadable ledger is an error, so it
/// never empties the list.
fn known_live() -> Result<Vec<Known>, String> {
    let store = vm::stacks::production()?;
    let mut chats: Vec<String> = store.owners().into_iter().map(|(_, chat)| chat).collect();
    chats.sort();
    chats.dedup();
    Ok(chats.iter().flat_map(|chat| store.mine(chat)).map(|s| Known { chat: s.chat, project: s.project, name: s.name }).collect())
}

// ---------------------------------------------------------------- the start

/// Starts each project in turn; `failed` hears each one that didn't start. Answers how many did.
fn start_each(projects: &[Chosen], start: &dyn Fn(&Chosen) -> Result<(), String>, failed: &dyn Fn(&Chosen, &str)) -> usize {
    let mut up = 0;
    for project in projects {
        match start(project) {
            Ok(()) => up += 1,
            Err(why) => failed(project, &why),
        }
    }
    up
}

/// The tab's own Start on the project; this one also wakes the VM. Blocking.
fn start_live(project: &Chosen) -> Result<(), String> {
    let sandbox = super::paths::sandbox_dir(&project.chat, false)?;
    let me = tools::agent_reads::Caller { chat: project.chat.clone(), project: String::new() };
    let out = tools::stack_call(&me, &sandbox, true, |ctx| vm::stacks::stack_action(ctx, &project.project, "start", ""));
    if out["ok"] == true {
        return Ok(());
    }
    Err(out["error"].as_str().unwrap_or("The project didn't start.").to_string())
}

fn report(project: &Chosen, why: &str) {
    events::store().append(&project.chat, &project.project, Draft { kind: events::Kind::Lifecycle, action: "start".into(), ok: Some(false), detail: json!({"message": format!("Didn't start with Ducky: {}", why.chars().take(600).collect::<String>())}), ..Draft::default() });
}

fn run_live() {
    // Nothing chosen (the default) costs one small file read.
    let any = {
        let _held = locked();
        read(&path()).is_ok_and(|all| !all.is_empty())
    };
    if !any || vm::refusal_here(vm::Later::Stacks).is_some() {
        return;
    }
    let projects = match known_live().and_then(|known| chosen(&path(), &known)) {
        Ok(projects) => projects,
        Err(why) => {
            tracing::warn!(%why, "no project was started with Ducky");
            return;
        }
    };
    // Each start holds the VM itself; these keep it up between two of them.
    let holds = std::cell::RefCell::new(Vec::new());
    start_each(
        &projects,
        &|project| {
            let out = start_live(project);
            holds.borrow_mut().extend(vm::engine::started().map(|engine| engine.hold()));
            out
        },
        &report,
    );
}

/// Called once from the sandbox's start-up; it only sets a timer.
pub fn start() {
    let Ok(rt) = tokio::runtime::Handle::try_current() else { return };
    rt.spawn(async {
        tokio::time::sleep(WAIT).await;
        let _ = tokio::task::spawn_blocking(run_live).await;
    });
}

// ---------------------------------------------------------------- the tab

/// `sandbox_autostart(project, on)`: puts a project on the list or takes it off, and answers
/// every project with its switch. An empty `project` only answers the list. `project` is the
/// compose project's name, or its row's id (`stack:<chat>/<project>`).
fn answer(path: &Path, args: &Fields, known: &[Known]) -> Value {
    let asked = args.get("project").and_then(Value::as_str).unwrap_or_default().trim();
    let picked = match chosen(path, known) {
        Ok(picked) => picked,
        Err(why) => return refusal("unavailable", why, None),
    };
    let picked = if asked.is_empty() {
        picked
    } else {
        let id = asked.strip_prefix("stack:").unwrap_or(asked);
        let Some(project) = known.iter().find(|k| k.project == id || format!("{}/{}", k.chat, k.project) == id) else {
            return refusal("not_found", format!("No project '{asked}' in the Sandbox tab; nothing changed."), Some("Refresh the list, then try again."));
        };
        let Some(on) = args.get("on").and_then(Value::as_bool) else {
            return refusal("invalid", "Say whether the project starts with Ducky: on or off.".into(), None);
        };
        let _held = locked();
        let changed = read(path).and_then(|mut all| {
            all.retain(|c| !(c.chat == project.chat && c.project == project.project));
            if on {
                all.push(Chosen { chat: project.chat.clone(), project: project.project.clone() });
            }
            write(path, all.clone()).map(|()| all)
        });
        match changed {
            Ok(all) => all,
            Err(why) => return refusal("unavailable", why, Some("Try again.")),
        }
    };
    let projects: Vec<Value> = known
        .iter()
        .map(|k| json!({"project": k.project, "name": k.name, "chat_id": k.chat, "on": picked.iter().any(|c| c.chat == k.chat && c.project == k.project)}))
        .collect();
    json!({"ok": true, "projects": projects})
}

/// The tab's calls; `name` is the panel method.
pub async fn tab(api: Arc<Api>, _name: &'static str, args: Fields) -> Value {
    if let Some(later) = super::platform_notice::later_here("autostart") {
        return later;
    }
    let mut out = tokio::task::spawn_blocking(move || match known_live() {
        Ok(known) => answer(&path(), &args, &known),
        Err(why) => refusal("unavailable", why, None),
    })
    .await
    .unwrap_or_else(|error| refusal("unknown", error.to_string(), None));
    // Two chats can both have a "shop": the page says whose it is.
    for row in out.get_mut("projects").and_then(Value::as_array_mut).into_iter().flatten() {
        let chat = row["chat_id"].as_str().unwrap_or_default().to_string();
        row["chat_title"] = json!(super::chat_title(&api, &chat).await);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn file(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("ducky-autostart-{tag}-{}", crate::api::uuid4())).join("autostart.json")
    }

    fn known(names: &[&str]) -> Vec<Known> {
        names.iter().map(|n| Known { chat: "chat-1".into(), project: format!("ducky-1-{n}"), name: n.to_string() }).collect()
    }

    fn args(value: Value) -> Fields {
        value.as_object().cloned().unwrap()
    }

    fn on(out: &Value) -> Vec<&str> {
        out["projects"].as_array().unwrap().iter().filter(|p| p["on"] == true).map(|p| p["name"].as_str().unwrap()).collect()
    }

    #[test]
    fn nothing_starts_when_the_list_is_empty() {
        let path = file("empty");
        let there = known(&["shop"]);
        let list = chosen(&path, &there).unwrap();
        let started = RefCell::new(0);
        let up = start_each(&list, &|_| { *started.borrow_mut() += 1; Ok(()) }, &|_, _| panic!("nothing to fail"));
        assert_eq!((up, *started.borrow()), (0, 0));
        let out = answer(&path, &args(json!({"project": "", "on": false})), &there);
        assert_eq!((out["projects"].as_array().unwrap().len(), on(&out).len()), (1, 0), "every project is off at first");
        assert!(!path.exists(), "looking writes nothing");
        // Start-up itself only sets a timer.
        let source = include_str!("autostart.rs");
        let body = &source[source.find("pub fn start()").unwrap()..];
        assert!(body.find("sleep(WAIT)").unwrap() < body.find("run_live").unwrap());
    }

    #[test]
    fn one_failure_doesnt_stop_the_next() {
        let list: Vec<Chosen> = ["a", "b", "c"].iter().map(|p| Chosen { chat: "chat-1".into(), project: p.to_string() }).collect();
        let (order, failures) = (RefCell::new(Vec::new()), RefCell::new(Vec::new()));
        let up = start_each(
            &list,
            &|p| {
                order.borrow_mut().push(p.project.clone());
                if p.project == "a" { Err("port 5432 is taken".into()) } else { Ok(()) }
            },
            &|p, why| failures.borrow_mut().push(format!("{}: {why}", p.project)),
        );
        assert_eq!((up, order.into_inner()), (2, vec!["a".to_string(), "b".into(), "c".into()]));
        assert_eq!(failures.into_inner(), ["a: port 5432 is taken"]);
    }

    #[test]
    fn a_failure_is_an_event_of_its_project() {
        let project = Chosen { chat: format!("chat-{}", crate::api::uuid4()), project: "ducky-1-shop".into() };
        report(&project, "port 5432 is taken");
        let page = events::store().page(events::Reader::Agent(&project.chat), &project.chat, &project.project, 0, 10).unwrap();
        assert_eq!(page.events.len(), 1);
        assert_eq!(page.events[0].draft.ok, Some(false));
        assert_eq!(page.events[0].draft.said(), "Didn't start with Ducky: port 5432 is taken");
    }

    #[test]
    fn a_project_is_switched_on_and_off_and_a_deleted_one_leaves_the_list() {
        let path = file("switch");
        let there = known(&["shop", "blog"]);
        let out = answer(&path, &args(json!({"project": "ducky-1-shop", "on": true})), &there);
        assert_eq!(on(&out), ["shop"]);
        answer(&path, &args(json!({"project": "ducky-1-shop", "on": true})), &there);
        assert_eq!(read(&path).unwrap().len(), 1, "twice on is once on the list");
        assert_eq!(on(&answer(&path, &args(json!({"project": "stack:chat-1/ducky-1-blog", "on": true})), &there)), ["shop", "blog"]);
        assert_eq!(on(&answer(&path, &args(json!({"project": "ducky-1-shop", "on": false})), &there)), ["blog"]);
        assert_eq!(answer(&path, &args(json!({"project": "nope", "on": true})), &there)["code"], "not_found");
        assert_eq!(answer(&path, &args(json!({"project": "ducky-1-shop"})), &there)["code"], "invalid");
        assert!(chosen(&path, &known(&["shop"])).unwrap().is_empty());
        assert!(read(&path).unwrap().is_empty(), "blog was taken down");
        // A damaged list is said, never read as empty and overwritten.
        std::fs::write(&path, "{").unwrap();
        assert_eq!(answer(&path, &args(json!({"project": "ducky-1-shop", "on": true})), &there)["code"], "unavailable");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{");
    }
}
