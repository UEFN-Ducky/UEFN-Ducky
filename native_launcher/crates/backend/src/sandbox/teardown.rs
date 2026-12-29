//! What ends when a chat's turn is cancelled, its sandbox is cleared, or Ducky shuts down.
//!
//! Only the chat's own things go: its terminals (by their folder inside its sandbox), its
//! programs, its relay forwards, its worktrees, its clusters, its VM box, its seats on shared networks
//! and what was saved for it (variables, kit answers, its template, its history). Another chat's terminal or
//! program is never touched, nor any program Ducky didn't start. The sandbox folder itself
//! is the caller's to remove (after this, so nothing still holds it).

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use super::{gitops, paths, programs, relay};
use crate::api::Api;
use crate::terminals::manager::MANAGER;

/// Why things end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// The turn was cancelled: its terminals close, launched apps keep running.
    Cancel,
    /// The chat's sandbox is cleared (or the chat deleted): everything of that chat.
    Clear,
    /// Nobody used the sandbox for a while (`sweep`) and nobody asked for this: what belongs to
    /// the folder goes with it. Clusters and the person's saved variables stay, and a sleeping
    /// VM is left asleep.
    Unused,
    /// Ducky quits: every sandbox program and forward; worktrees and boxes stay for next time.
    Shutdown,
}

/// What a reason stops.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Steps {
    pub terminals: bool,
    pub programs: bool,
    pub relays: bool,
    pub worktrees: bool,
    pub vm_box: bool,
    /// The walls' leftovers in the sandbox (`Packages\sandbox.*` on Windows), last.
    pub sweep: bool,
}

pub const fn steps(why: Why) -> Steps {
    match why {
        Why::Cancel => Steps { terminals: true, programs: false, relays: false, worktrees: false, vm_box: false, sweep: false },
        Why::Clear | Why::Unused => Steps { terminals: true, programs: true, relays: true, worktrees: true, vm_box: true, sweep: true },
        Why::Shutdown => Steps { terminals: false, programs: true, relays: true, worktrees: false, vm_box: false, sweep: false },
    }
}

/// What sweeps a sandbox folder of the walls' leftovers (tests pass their own).
type Sweep = fn(&Path);

/// A terminal in `cwd` belongs to the chat whose sandbox is `sandbox`.
pub fn is_chats(cwd: &str, sandbox: &Path) -> bool {
    !cwd.is_empty() && paths::is_inside(Path::new(cwd), sandbox)
}

/// End `conv_id`'s things for `why` (never another chat's). The answer names what went:
/// `terminals_closed`, `programs` (programs::stop's answer), `relays_closed`,
/// `worktrees_removed` (paths only, never a remote URL), `box_removed` and `swept`.
/// `api` = `None` for a caller with no `Api` (a deleted chat, whose terminals
/// `stop_before_delete` already closed): the terminal step is skipped, the rest runs.
/// A step that fails never stops the next one.
pub async fn chat(api: Option<&Arc<Api>>, conv_id: &str, why: Why) -> Value {
    // Every OS: it does nothing where the walls leave nothing behind.
    chat_with(api, conv_id, why, super::walls::teardown).await
}

async fn chat_with(api: Option<&Arc<Api>>, conv_id: &str, why: Why, sweep: Sweep) -> Value {
    let todo = steps(why);
    let mut answer = json!({"ok": true, "why": format!("{why:?}").to_lowercase()});
    if let (true, Some(api)) = (todo.terminals, api) {
        let closed = match why {
            Why::Cancel => MANAGER.close_for_turn_end(api, conv_id).await,
            _ => close_terminals_in(api, conv_id).await,
        };
        answer["terminals_closed"] = json!(closed);
    }
    if todo.programs {
        answer["programs"] = programs::stop(conv_id, 0).await;
        // Background image runs: containers in the VM, which outlive this process.
        answer["image_runs_stopped"] = json!(super::stop_all_background_images(conv_id).await);
    }
    if todo.relays {
        answer["relays_closed"] = json!(relay::close_chat(conv_id));
    }
    if todo.worktrees {
        answer["worktrees_removed"] = json!(gitops::remove_worktrees(conv_id).await);
    }
    if todo.vm_box && why == Why::Unused {
        if vm_is_up(conv_id).await {
            answer["box_removed"] = json!(remove_box(conv_id).await == Ok(true));
            answer["networks_left"] = leave_networks(conv_id).await;
        }
        forget_made(conv_id).await;
    } else if todo.vm_box {
        // While the sandbox folder is still there: a cluster's claims are checked against it.
        let (removed, kept) = super::tools::clear_chat_clusters(conv_id).await;
        for (key, rows) in [("clusters_removed", removed), ("clusters_kept", kept)] {
            if !rows.is_empty() {
                answer[key] = json!(rows);
            }
        }
        match remove_box(conv_id).await {
            Ok(removed) => answer["box_removed"] = json!(removed),
            Err(error) => {
                answer["box_removed"] = json!(false);
                answer["box_error"] = json!(error);
            }
        }
        // Other chats on a shared network stop listing a cleared one.
        answer["networks_left"] = leave_networks(conv_id).await;
        // After the box: until it is gone it still runs from its template's image.
        forget_choices(conv_id).await;
    }
    // After every stop (nothing walled still uses the folders), before the caller deletes
    // the sandbox. A sweep that fails is recorded; the teardown goes on.
    if todo.sweep {
        if let Ok(sandbox) = paths::sandbox_dir(conv_id, false) {
            match tokio::task::spawn_blocking(move || sandbox.is_dir().then(|| sweep(&sandbox)).is_some()).await {
                Ok(swept) => answer["swept"] = json!(swept),
                Err(error) => {
                    answer["swept"] = json!(false);
                    answer["sweep_error"] = json!(error.to_string());
                }
            }
        }
    }
    answer
}

/// What Ducky saved about a sandbox's folder outside it: the template it started from, how far
/// its kit is and its meters' history.
async fn forget_made(conv_id: &str) {
    let cid = conv_id.to_string();
    let _ = tokio::task::spawn_blocking(move || {
        super::templates::forget(&cid);
        super::kit::forget(&cid);
        super::stats_tool::forget_sandbox(&cid);
    })
    .await;
}

/// The chat's machine answers without being started. Never set up: it does not.
async fn vm_is_up(conv_id: &str) -> bool {
    let cid = conv_id.to_string();
    tokio::task::spawn_blocking(move || !super::vm_asleep(super::vm::production_for(&cid).as_deref())).await.unwrap_or(false)
}

/// Everything Ducky saved for a chat's sandbox outside its folder ([`forget_made`]), the
/// variables the person saved for it too.
pub async fn forget_choices(conv_id: &str) {
    forget_made(conv_id).await;
    let cid = conv_id.to_string();
    let done = tokio::task::spawn_blocking(move || super::env_store::forget(&cid)).await;
    if let Ok(Err(why)) = done {
        eprintln!("[sandbox] the saved variables of {conv_id} stay: {why}");
    }
}

/// Ducky quitting: every chat's programs and forwards; how many programs there were. Its VM and
/// cluster machine stop once this process is gone, by a helper this only starts
/// (`vm::at_close`): a stop sent from here would hold up the close, or outlive it.
pub async fn shutdown() -> usize {
    debug_assert!(!steps(Why::Shutdown).worktrees);
    relay::close_all();
    super::stop_background_images(None).await;
    let ended = programs::stop_everything().await;
    let _ = tokio::task::spawn_blocking(super::vm::at_close::hand_over).await;
    ended
}

/// Close every terminal whose folder is inside this chat's sandbox and wait (5 s at most) for
/// them to go: Windows keeps a folder that is a live shell's current folder.
async fn close_terminals_in(api: &Arc<Api>, conv_id: &str) -> Vec<String> {
    let Ok(sandbox) = paths::sandbox_dir(conv_id, false) else { return Vec::new() };
    let api = Arc::clone(api);
    let shells = tokio::task::spawn_blocking(move || MANAGER.close_where(&api, |cwd| is_chats(cwd, &sandbox))).await.unwrap_or_default();
    for _ in 0..50 {
        if shells.iter().all(|shell| !shell.is_alive()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    shells.iter().map(|shell| shell.id.clone()).collect()
}

/// Test hook: chats that "have" a box in tests. `remove_box` removes theirs (`Ok(true)`)
/// without a VM engine. Each test uses its own chat id, so parallel tests never meet.
#[cfg(test)]
pub(crate) static TEST_BOXES: std::sync::Mutex<std::collections::BTreeSet<String>> = std::sync::Mutex::new(std::collections::BTreeSet::new());

/// The chat's box in its machine; `Ok(false)` when there is no VM engine on this PC, or the machine was never made (no box can be in it, and asking would set the VM up).
async fn remove_box(conv_id: &str) -> Result<bool, String> {
    #[cfg(test)]
    if TEST_BOXES.lock().unwrap_or_else(|p| p.into_inner()).remove(conv_id) {
        return Ok(true);
    }
    let cid = conv_id.to_string();
    tokio::task::spawn_blocking(move || {
        use super::vm::engine::{Driver, PodmanDriver};
        let machine = super::vm::machine_of(&cid);
        if !PodmanDriver::for_machine(&machine).set_up_before() {
            return Ok(false);
        }
        match super::vm::production_of(&machine) {
            Some(engine) => super::vm::guest::remove_box(engine.as_ref(), &cid).map(|()| true),
            None => Ok(false),
        }
    })
    .await
    .map_err(|error| error.to_string())?
}

/// Leave every shared network the chat is on (`networks::leave_all`). Nothing is asked of the
/// VM when the chat has no seat; with no VM set up the seats still go back.
async fn leave_networks(conv_id: &str) -> Value {
    let Ok(sandbox) = paths::sandbox_dir(conv_id, false) else { return json!([]) };
    let cid = conv_id.to_string();
    let machine = super::vm::machine_of(conv_id);
    let engine = move || {
        use super::vm::engine::{Driver, PodmanDriver};
        PodmanDriver::for_machine(&machine).set_up_before().then(|| super::vm::production_of(&machine)).flatten()
    };
    tokio::task::spawn_blocking(move || leave_networks_in(&sandbox, &cid, engine)).await.unwrap_or_else(|error| json!({"error": error.to_string()}))
}

pub(super) fn leave_networks_in(sandbox: &Path, conv_id: &str, engine: impl FnOnce() -> Option<Box<dyn super::vm::Engine>>) -> Value {
    use super::vm::networks::{self, Chat, Ledger};
    let ledger = Ledger::beside(sandbox);
    let owner = super::vm::OwnerKey::new(conv_id, "network");
    let me = Chat { owner: &owner, title: "", sandbox };
    if !networks::on_any(&ledger, &me) {
        return json!([]);
    }
    let left = match engine() {
        Some(engine) => networks::leave_all(engine.as_ref(), &ledger, &me),
        None => networks::leave_all(&networks::NoVm, &ledger, &me),
    };
    match left {
        Ok(names) => json!(names),
        Err(error) => json!({"error": error}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cancel_keeps_launched_apps_and_their_forwards() {
        let cancel = steps(Why::Cancel);
        assert!(cancel.terminals);
        assert!(!cancel.programs && !cancel.relays && !cancel.worktrees && !cancel.vm_box);
    }

    #[test]
    fn a_clear_ends_everything_of_that_chat() {
        assert_eq!(steps(Why::Clear), Steps { terminals: true, programs: true, relays: true, worktrees: true, vm_box: true, sweep: true });
    }

    /// The sweep used the full clear: after two days it took a chat's clusters down and forgot
    /// the variables the person had saved for it.
    #[test]
    fn an_unused_sandbox_takes_no_cluster_and_no_saved_variable_with_it() {
        let source = include_str!("teardown.rs");
        let chat = &source[source.find("async fn chat_with(").unwrap()..];
        let unused = &chat[chat.find("if todo.vm_box && why == Why::Unused {").unwrap()..chat.find("} else if todo.vm_box {").unwrap()];
        assert!(!unused.contains("clear_chat_clusters") && !unused.contains("forget_choices"), "{unused}");
        let (up, asked) = (unused.find("if vm_is_up(conv_id).await {").unwrap(), unused.find("remove_box(").unwrap());
        assert!(up < asked && asked < unused.find("leave_networks(").unwrap(), "a sleeping VM is asked nothing: {unused}");
        let made = &source[source.find("async fn forget_made(").unwrap()..];
        assert!(!made[..made.find("\n}\n").unwrap()].contains("env_store"));
    }

    #[test]
    fn a_shutdown_stops_programs_and_keeps_worktrees_and_boxes() {
        let quit = steps(Why::Shutdown);
        assert!(quit.programs && quit.relays);
        assert!(!quit.worktrees && !quit.vm_box && !quit.sweep);
        assert!(!steps(Why::Cancel).sweep);
    }

    /// What the fake sweeper saw: (sandbox, folder still there, chat's programs left).
    static SWEPT: std::sync::Mutex<Vec<(std::path::PathBuf, bool, usize)>> = std::sync::Mutex::new(Vec::new());

    fn record_sweep(sandbox: &Path) {
        let conv = sandbox.file_name().unwrap().to_string_lossy().into_owned();
        SWEPT.lock().unwrap().push((sandbox.to_path_buf(), sandbox.is_dir(), programs::of(&conv).len()));
    }

    #[tokio::test]
    async fn teardown_sweeps_after_the_programs_stop() {
        let id = "teardown-sweep-order";
        let sandbox = paths::sandbox_dir(id, true).unwrap();
        // Its box is a test box: a PC with Ducky's VM set up never answers for the test.
        TEST_BOXES.lock().unwrap().insert(id.into());
        let answer = chat_with(None, id, Why::Clear, record_sweep).await;
        let seen: Vec<_> = SWEPT.lock().unwrap().iter().filter(|(dir, ..)| *dir == sandbox).cloned().collect();
        // Swept once, with no program of the chat left, while the folder was still there
        // (the caller deletes it after).
        assert_eq!(seen, vec![(sandbox.clone(), true, 0)]);
        assert_eq!(answer["swept"], json!(true));
        paths::remove_tree(&sandbox);
        // And in the code: stop, then sweep.
        let body = include_str!("teardown.rs");
        let (stop, sweep) = (body.find("programs::stop(conv_id, 0)").unwrap(), body.find("sweep(&sandbox)").unwrap());
        assert!(stop < sweep, "the sweep comes after the programs stop");
        assert!(body.contains("super::walls::teardown(sandbox)"));
    }

    #[tokio::test]
    async fn a_failed_sweep_does_not_fail_the_teardown() {
        let id = "teardown-failed-sweep";
        let sandbox = paths::sandbox_dir(id, true).unwrap();
        TEST_BOXES.lock().unwrap().insert(id.into());
        let answer = chat_with(None, id, Why::Clear, |_| panic!("the folder is in use")).await;
        assert_eq!(answer["ok"], json!(true));
        assert_eq!(answer["swept"], json!(false));
        assert!(answer["sweep_error"].as_str().is_some());
        // The steps before it still ran.
        assert_eq!(answer["box_removed"], json!(true));
        assert!(answer.get("programs").is_some());
        assert_eq!(answer["image_runs_stopped"], json!([]), "no image run of this chat");
        paths::remove_tree(&sandbox);
    }

    #[test]
    fn clear_and_quit_stop_the_background_image_runs() {
        let source = include_str!("teardown.rs");
        let body = |head: &str| {
            let at = &source[source.find(head).unwrap()..];
            at[..at.find("\n}\n").unwrap()].to_string()
        };
        let chat = body("async fn chat_with(");
        let programs = chat.find("if todo.programs {").unwrap();
        assert!(chat[programs..].find("super::stop_all_background_images(conv_id).await").unwrap() < chat[programs..].find("if todo.relays").unwrap(), "a clear (programs step) stops them");
        assert!(body("pub async fn shutdown() -> usize {").contains("super::stop_background_images(None).await"), "quitting stops every chat's");
        assert!(!steps(Why::Cancel).programs, "a cancelled turn keeps them, like launched apps");
    }

    /// A machine's stop outlives the process that sent it: sent from the close itself, quitting
    /// and opening Ducky again failed on it. The close only starts the helper, last, when no
    /// program of Ducky's works on a machine any more.
    #[test]
    fn quitting_hands_the_machines_to_the_helper_and_stops_none_itself() {
        let source = include_str!("teardown.rs");
        let quit = &source[source.find("pub async fn shutdown() -> usize {").unwrap()..];
        let quit = &quit[..quit.find("\n}\n").unwrap()];
        let (programs, helper) = (quit.find("programs::stop_everything().await").unwrap(), quit.find("vm::at_close::hand_over").unwrap());
        assert!(programs < helper, "{quit}");
        assert!(!["cluster::", "stop_now", "stop_vm", "stop_free"].iter().any(|stop| quit.contains(stop)), "{quit}");
    }

    #[test]
    fn clearing_one_chat_leaves_a_second_chat_s_terminal() {
        let root = std::env::temp_dir().join("ducky-teardown-test");
        let (one, two) = (root.join("chat-1"), root.join("chat-12"));
        assert!(is_chats(&one.join("work").to_string_lossy(), &one));
        assert!(is_chats(&one.to_string_lossy(), &one));
        assert!(!is_chats(&two.join("work").to_string_lossy(), &one));
        assert!(!is_chats(&root.to_string_lossy(), &one));
        assert!(!is_chats("", &one));
    }

    #[tokio::test]
    async fn a_clear_without_an_api_still_ends_the_box_and_forwards() {
        TEST_BOXES.lock().unwrap().insert("teardown-no-api".into());
        let answer = chat(None, "teardown-no-api", Why::Clear).await;
        assert_eq!(answer["box_removed"], json!(true));
        assert_eq!(answer["relays_closed"], json!(0));
        assert!(answer.get("terminals_closed").is_none());
        assert!(!TEST_BOXES.lock().unwrap().contains("teardown-no-api"));
    }

    #[test]
    fn a_cleared_chat_gives_its_network_seats_back() {
        use super::super::vm::networks::{self, Ledger, Seat, Seats};
        let root = std::env::temp_dir().join(format!("ducky-teardown-net-{}", crate::api::uuid4()));
        let (gone, stays) = (root.join("chat-gone"), root.join("chat-stays"));
        std::fs::create_dir_all(&gone).unwrap();
        std::fs::create_dir_all(&stays).unwrap();
        paths::record(&gone, "network", json!({"action": "join", "name": "team-dev"}));
        let seat = |title: &str| Seat { title: title.into(), members: Vec::new() };
        let seats: Seats = [("team-dev".to_string(), [("chat-gone".to_string(), seat("Gone")), ("chat-stays".to_string(), seat("Stays"))].into_iter().collect())].into_iter().collect();
        let ledger = Ledger::beside(&gone);
        std::fs::write(&ledger.path, serde_json::to_vec(&seats).unwrap()).unwrap();
        // No VM on this PC: the seat goes back all the same.
        assert_eq!(leave_networks_in(&gone, "chat-gone", || None), json!(["team-dev"]));
        assert_eq!(networks::status(&ledger, "chat-stays")[0]["other_chats"], json!([]), "the other chat no longer lists it");
        assert_eq!(networks::status(&ledger, "chat-gone"), json!([]));
        // A chat on no network asks no VM.
        assert_eq!(leave_networks_in(&root.join("chat-none"), "chat-none", || panic!("no VM is asked")), json!([]));
        let _ = std::fs::remove_dir_all(&root);
        // A clear runs it, in the box step that only a clear has.
        let source = include_str!("teardown.rs");
        let chat = &source[source.find("async fn chat_with(").unwrap()..];
        let chat = &chat[..chat.find("\n}\n").unwrap()];
        let chat = &chat[chat.find("} else if todo.vm_box {").unwrap()..];
        let (boxed, left) = (chat.find("if todo.vm_box {").unwrap(), chat.find("leave_networks(conv_id).await").unwrap());
        assert!(boxed < left && left < chat.find("if todo.sweep {").unwrap());
        let (clusters, gone, choices) = (chat.find("clear_chat_clusters(conv_id)").unwrap(), chat.find("remove_box(conv_id)").unwrap(), chat.find("forget_choices(conv_id)").unwrap());
        assert!(boxed < clusters && clusters < gone && gone < choices, "a clear and a chat's delete both take the clusters and what was saved");
        assert!(!steps(Why::Cancel).vm_box && !steps(Why::Shutdown).vm_box, "a cancel or a quit keeps the seats");
    }

    #[test]
    fn a_vm_that_was_never_set_up_is_not_asked_for_a_box() {
        let source = include_str!("teardown.rs");
        let body = &source[source.find("async fn remove_box(").unwrap()..];
        let body = &body[..body.find("\n}\n").unwrap()];
        let (made, asked) = (body.find("if !PodmanDriver::for_machine(&machine).set_up_before() {").unwrap(), body.find("super::vm::production_of(&machine)").unwrap());
        assert!(made < asked, "the file check comes before anything that can wake the VM");
    }

    #[tokio::test]
    async fn no_vm_engine_means_no_box_to_remove_not_an_error() {
        if super::super::vm::production().is_none() {
            assert_eq!(remove_box("chat-1").await, Ok(false));
        }
    }
}
