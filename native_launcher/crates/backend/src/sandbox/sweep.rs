//! What Ducky clears by itself: sandboxes and build folders nobody used for a while (`keep`'s
//! rules), on a timer, at the first sandbox call after an hour without one, and for
//! `prune_sandboxes`.
//!
//! Nobody asked for what goes here, so it is never a clear ([`super::clear`]). A sandbox stays
//! while something works in it, while its chat is in use, while its keep note runs, while its
//! chat has containers, stacks, pods or clusters (they may use its files), while an app launched
//! from it can be started again, and while it holds code saved nowhere else. What goes is its
//! folder and what Ducky made for that folder. Containers, volumes and clusters are never
//! touched, the person's saved variables stay, and a sleeping VM is left asleep.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::keep::{self, Rules, Stay};
use super::walls::level::{level_for, Level};
use super::{blocking, containers, dispatch, fail, gitops, inventory, local_servers, locked, paths, programs, teardown, vm};
use crate::api::Api;
use crate::terminals::manager::MANAGER;

/// The first round after the backend starts, then one every half hour.
const FIRST: Duration = Duration::from_secs(120);
const EVERY: Duration = Duration::from_secs(1800);
/// How long `sandbox_disk` may ask git about sandboxes the next round would remove.
const LOOK_FOR: Duration = Duration::from_secs(45);
static SWEEPING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// One round at a time: the timer's, a sandbox call's and `prune_sandboxes`' never meet.
static ONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static LAST: Mutex<Option<Instant>> = Mutex::new(None);

/// What one round knows about the chats that have a sandbox. The folders, and what works in
/// them, are looked at again before each delete.
struct Seen {
    rules: Rules,
    /// This store knows a chat at all: an empty or unreadable one clears nothing.
    stores_chats: bool,
    /// Chats the store has no row for (any account's).
    gone: BTreeSet<String>,
    /// When each other chat was last written to.
    worked: HashMap<String, f64>,
    /// Chats with containers, stacks, pods or clusters. `Err`: a list can't be read, so no chat
    /// can be said to have none.
    holders: Result<BTreeSet<String>, String>,
}

async fn look(api: &Arc<Api>) -> Seen {
    let (mut gone, mut worked, mut stores_chats) = (BTreeSet::new(), HashMap::new(), false);
    if let Ok(chats) = api.repos.chats().await {
        stores_chats = chats.has_rows().await.unwrap_or(false);
        for row in blocking(paths::list_sandboxes).await.unwrap_or_default() {
            let Some(id) = row["conv_id"].as_str().map(str::to_string) else { continue };
            // Nothing is deleted on a failed lookup.
            match chats.conv_updated(id.clone()).await.unwrap_or_else(|_| Some(paths::now())) {
                Some(at) => {
                    worked.insert(id, at);
                }
                None => {
                    gone.insert(id);
                }
            }
        }
    }
    let (rules, holders) = blocking(|| (keep::rules_now(), holders())).await.unwrap_or_else(|why| (keep::rules(u64::MAX), Err(why)));
    Seen { rules, stores_chats, gone, worked, holders }
}

/// Every chat with containers, stacks, pods or clusters of its own: Ducky's records on this PC,
/// and what the engine lists when it is up. Starts nothing. Blocking.
fn holders() -> Result<BTreeSet<String>, String> {
    let mut chats: BTreeSet<String> = containers::container_owners()?.into_iter().collect();
    chats.extend(vm::stacks::production()?.owners().into_iter().map(|(_, chat)| chat));
    chats.extend(vm::kube_play::pod_owners(&vm::kube_play::runtime_dir()).into_iter().map(|(_, chat)| chat));
    chats.extend(vm::cluster::list().into_iter().map(|(_, owner, _)| owner.chat));
    if let Some(listed) = inventory::shared().and_then(|inv| inv.refresh("service")) {
        // A sandbox's own box is the sandbox, not something of the chat's beside it.
        chats.extend(listed.rows.into_iter().filter(|row| !super::rows::ducky_own(row)).map(|row| row.owner_chat));
    }
    Ok(chats)
}

/// What works in the sandbox `dir` of `id` now, in words: an app launched from it, a run, or a
/// terminal in its folder. Blocking.
fn at_work(id: &str, dir: &Path) -> Option<&'static str> {
    if programs::of(id).iter().any(|prog| prog.alive()) {
        return Some("a program of it runs");
    }
    if super::runs_now(Some(id)) || MANAGER.works_where(|cwd| teardown::is_chats(cwd, dir)) {
        return Some("a command runs in it");
    }
    None
}

/// Something works in any sandbox: a build or a test run may use the shared build folder.
fn any_at_work() -> bool {
    programs::all().iter().any(|prog| prog.alive()) || super::runs_now(None) || MANAGER.works_where(|cwd| paths::is_sandbox_path(Path::new(cwd), ""))
}

/// One sandbox as [`why_it_stays`] judges it.
struct Facts<'a> {
    at_work: Option<&'a str>,
    /// A delete of it was begun and could not finish: only its leftovers are here.
    half_deleted: bool,
    /// Seconds since its chat was last written to.
    chat_idle_s: f64,
    holders: Result<bool, &'a str>,
    launched_apps: bool,
    /// It runs in a Linux VM of Ducky's, which sleeps now: its box can't go with it.
    box_asleep: bool,
}

/// Why a sandbox stays however long nobody used it. Its keep note (`keep::note`) and its code
/// (`gitops::unsaved`) are asked beside this.
fn why_it_stays(rules: &Rules, facts: &Facts) -> Option<Stay> {
    let stay = |why: &str, builds: bool| Some(Stay { why: why.into(), builds });
    if let Some(why) = facts.at_work {
        return stay(why, true);
    }
    if facts.half_deleted {
        return None;
    }
    if facts.holders == Ok(true) {
        return stay("its chat has containers, a stack or a cluster", true);
    }
    if facts.chat_idle_s <= rules.remove_after_s {
        return stay("its chat is in use", facts.chat_idle_s <= rules.builds_after_s);
    }
    if let Err(why) = facts.holders {
        return stay(&format!("nobody can say whether its chat has containers ({why})"), false);
    }
    if facts.launched_apps {
        return stay("an app launched from it can be started again", false);
    }
    facts.box_asleep.then(|| Stay { why: "its Linux box can only be removed while Ducky's Linux runs".into(), builds: false })
}

/// [`why_it_stays`] of `id`'s sandbox as it is now. Blocking.
fn stays(seen: &Seen, id: &str) -> Option<Stay> {
    let dir = match paths::sandbox_dir_in_place(id) {
        Ok(dir) => dir,
        Err(why) => return Some(Stay { why, builds: true }),
    };
    let facts = Facts {
        at_work: at_work(id, &dir),
        half_deleted: paths::is_gone(&dir),
        chat_idle_s: paths::now() - seen.worked.get(id).copied().unwrap_or_default(),
        holders: seen.holders.as_ref().map(|chats| chats.contains(id)).map_err(String::as_str),
        launched_apps: !super::launches(&paths::events(&dir)).is_empty(),
        box_asleep: level_for(id) == Level::Vm && super::vm_asleep(vm::production_for(id).as_deref()),
    };
    why_it_stays(&seen.rules, &facts)
}

/// The chats whose sandbox may go now (`paths::prunable`). `Err`: why this round is refused as a
/// whole. A sandbox with code saved nowhere else is still among them ([`unsaved`]).
async fn unused(seen: &Arc<Seen>) -> Result<Vec<String>, String> {
    let seen = Arc::clone(seen);
    blocking(move || paths::prunable(paths::now(), seen.rules.remove_after_s, seen.stores_chats, &|id| !seen.gone.contains(id), &|id| stays(&seen, id).is_some())).await?
}

/// Code in `id`'s sandbox that would be lost with it (`gitops::unsaved`). An answer that keeps
/// one is remembered until the sandbox is used again: git reads whole projects for it.
async fn unsaved(id: &str) -> Option<String> {
    static FOUND: LazyLock<Mutex<HashMap<String, (f64, String)>>> = LazyLock::new(Mutex::default);
    let dir = match paths::sandbox_dir_in_place(id) {
        Ok(dir) => dir,
        Err(why) => return Some(why),
    };
    let there = dir.clone();
    let (gone, used) = blocking(move || (paths::is_gone(&there), paths::last_used(&there))).await.unwrap_or((false, 0.0));
    if gone {
        return None;
    }
    if let Some((_, why)) = locked(&FOUND).get(id).filter(|(at, _)| *at == used).cloned() {
        return Some(why);
    }
    let found = gitops::unsaved(dir).await;
    if let Some(why) = &found {
        locked(&FOUND).insert(id.to_string(), (used, why.clone()));
    }
    found
}

/// Removes every sandbox nothing keeps; the chats they were of. `Err`: why this round is refused
/// as a whole.
pub(crate) async fn prune(api: &Arc<Api>) -> Result<Vec<String>, String> {
    let Ok(_one) = ONE.try_lock() else { return Err("Ducky is already cleaning up sandboxes.".into()) };
    let seen = Arc::new(look(api).await);
    let mut removed = Vec::new();
    for id in unused(&seen).await? {
        // Asked again last: the ones before it can take minutes, and its chat may be back.
        if unsaved(&id).await.is_some() || !unused(&seen).await.is_ok_and(|still| still.contains(&id)) {
            continue;
        }
        remove(api, &id, seen.gone.contains(&id)).await;
        removed.push(id);
    }
    Ok(removed)
}

/// Removes one unused sandbox: `teardown`'s `Unused` part, then its folder. `chat_gone`: the
/// chat was deleted, so what the person saved for it goes as well.
async fn remove(api: &Arc<Api>, id: &str, chat_gone: bool) {
    let cid = id.to_string();
    let _ = blocking(move || local_servers::forget(&cid)).await;
    let cid = id.to_string();
    let Ok(Ok(dir)) = blocking(move || paths::sandbox_dir(&cid, false)).await else { return };
    teardown::chat(Some(api), id, teardown::Why::Unused).await;
    let _ = blocking(move || {
        // What another program still holds goes with the next round.
        if !paths::remove_tree(&dir).is_empty() {
            paths::mark_gone(&dir);
        }
    })
    .await;
    super::forget_size(id);
    if chat_gone {
        teardown::forget_choices(id).await;
    }
}

/// One round: every sandbox nothing keeps goes ([`prune`]), idle ones lose their build folders,
/// and an overfull shared build folder is emptied. What it freed.
async fn sweep(api: &Arc<Api>) -> Value {
    *locked(&LAST) = Some(Instant::now());
    let cleared = prune(api).await.unwrap_or_else(|why| {
        tracing::warn!(target: "sandbox", "sandbox clean-up stopped: {why}");
        Vec::new()
    });
    let seen = look(api).await;
    let swept = blocking(move || {
        let now = paths::now();
        let builds = keep::sweep_builds(&paths::list_sandboxes(), now, &seen.rules, &|id| stays(&seen, id).is_some_and(|stay| stay.builds));
        (builds, keep::sweep_shared(&paths::cargo_target_root(), now, &any_at_work), seen.rules)
    })
    .await;
    let Ok((builds, shared, rules)) = swept else { return fail("The sweep stopped unexpectedly.") };
    let freed = builds.bytes + shared.unwrap_or(0);
    if !cleared.is_empty() || freed > 0 {
        tracing::info!(target: "sandbox", "sandbox sweep: {} sandboxes cleared, {} build folders and {:.2} GB freed", cleared.len(), builds.folders.len(), keep::gb(freed));
    }
    json!({
        "ok": true, "sandboxes_cleared": cleared, "build_folders_removed": builds.folders.len(), "freed_gb": keep::gb(freed),
        "shared_build_folder_emptied": shared.is_some(), "low_disk": rules.low_disk,
        "kept": builds.kept.iter().map(|(id, why)| json!({"conv_id": id, "reason": why})).collect::<Vec<_>>(),
    })
}

/// The sweep on a timer, once per backend. A weak handle: the loop ends with the app. While the
/// person plays, a round is left out: deleting a big build folder keeps the disk busy.
pub fn start_sweeper(api: Arc<Api>) {
    if SWEEPING.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    let api = Arc::downgrade(&api);
    tokio::spawn(async move {
        tokio::time::sleep(FIRST).await;
        loop {
            let Some(app) = api.upgrade() else { return };
            if !blocking(|| crate::proc::game_runs(&crate::proc::table())).await.unwrap_or(false) {
                sweep(&app).await;
            }
            drop(app);
            tokio::time::sleep(EVERY).await;
        }
    });
}

/// At most once an hour, with a sandbox call: [`prune`], where no timer runs.
pub(super) async fn now_and_then(api: &Arc<Api>) {
    {
        let mut last = locked(&LAST);
        if last.is_some_and(|at| at.elapsed() < Duration::from_secs(3600)) {
            return;
        }
        *last = Some(Instant::now());
    }
    // The busybox sh an older Ducky downloaded: antivirus flags it, nothing uses it now.
    let _ = blocking(super::runtimes::remove_old_sh).await;
    if let Err(why) = prune(api).await {
        tracing::warn!(target: "sandbox", "sandbox clean-up stopped: {why}");
    }
}

/// `sandbox_disk` for `chat`: `keep` leaves its keep note (for `hours`), `release` takes it
/// away, neither reads every sandbox's size, owner, note and what the next sweep does.
pub(crate) async fn disk(api: &Arc<Api>, chat: &str, keep_reason: Option<String>, hours: f64, release: bool) -> Value {
    let cid = chat.to_string();
    if release || keep_reason.is_some() {
        let out = blocking(move || {
            let sandbox = paths::sandbox_dir(&cid, false)?;
            if release {
                let had = keep::release(&sandbox);
                return Ok(json!({"ok": true, "released": had, "note": if had { "The keep note is gone: the sweep's limits apply to this sandbox again." } else { "This sandbox had no keep note." }}));
            }
            let kept = keep::write(&sandbox, &cid, &keep_reason.unwrap_or_default(), hours, paths::now())?;
            Ok::<_, String>(json!({"ok": true, "keep": kept, "note": "The sweep leaves this sandbox alone until then. sandbox_clear it, or sandbox_disk(release=true), once it can go."}))
        })
        .await;
        return dispatch::answer(out.and_then(|out| out));
    }
    programs::reap().await;
    let seen = look(api).await;
    let free = blocking(keep::free_now).await.unwrap_or(u64::MAX);
    let read = blocking(move || {
        let mut rows = paths::list_sandboxes();
        let mut stay = HashMap::new();
        for row in &mut rows {
            let Some(id) = row["conv_id"].as_str().map(str::to_string) else { continue };
            // Work in its chat is use of it; a half-deleted one stays at 0.
            let used = row["last_used"].as_f64().unwrap_or_default();
            if used > 0.0 {
                row["last_used"] = json!(used.max(seen.worked.get(&id).copied().unwrap_or_default()));
            }
            if let Some(why) = stays(&seen, &id) {
                stay.insert(id, why);
            }
        }
        (rows, stay, seen.rules)
    });
    let Ok((rows, mut stay, rules)) = read.await else { return fail("Reading the sandboxes stopped unexpectedly.") };
    let started = Instant::now();
    for id in keep::doomed(&rows, paths::now(), &rules, &stay) {
        let why = if started.elapsed() < LOOK_FOR { unsaved(&id).await } else { Some("whether its code is saved is looked at then".into()) };
        if let Some(why) = why {
            stay.insert(id, Stay { why, builds: false });
        }
    }
    let read = blocking(move || {
        let works = |id: &str| paths::sandbox_dir_in_place(id).is_ok_and(|dir| at_work(id, &dir).is_some());
        keep::report(&rows, paths::now(), &rules, &works, &stay, &paths::cargo_target_root(), free)
    });
    let Ok(mut out) = read.await else { return fail("Reading the sandboxes stopped unexpectedly.") };
    if let Some(rows) = out["sandboxes"].as_array_mut() {
        for row in rows {
            let id = crate::store::pyjson::pystr(&row["conv_id"]);
            row["title"] = json!(super::chat_title(api, &id).await);
            row["yours"] = json!(id == chat);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn idle() -> Facts<'static> {
        Facts { at_work: None, half_deleted: false, chat_idle_s: 1e9, holders: Ok(false), launched_apps: false, box_asleep: false }
    }

    /// Only launched programs kept a sandbox: a build, a test run, a stack or a chat at work
    /// through its files did not.
    #[test]
    fn a_sandbox_in_any_use_stays() {
        let rules = keep::rules(u64::MAX);
        let stay = |facts: Facts| why_it_stays(&rules, &facts);
        assert_eq!(stay(idle()), None, "nothing keeps it: it goes");
        for (facts, builds) in [
            (Facts { at_work: Some("a command runs in it"), ..idle() }, true),
            (Facts { holders: Ok(true), ..idle() }, true),
            (Facts { chat_idle_s: 60.0, ..idle() }, true),
            (Facts { chat_idle_s: rules.builds_after_s + 60.0, ..idle() }, false),
            (Facts { holders: Err("damaged"), ..idle() }, false),
            (Facts { launched_apps: true, ..idle() }, false),
            (Facts { box_asleep: true, ..idle() }, false),
        ] {
            let kept = stay(facts).expect("it stays");
            assert_eq!(kept.builds, builds, "{}", kept.why);
        }
        // A chat at work an hour ago with containers: its build folders may be theirs.
        assert!(stay(Facts { chat_idle_s: rules.builds_after_s + 60.0, holders: Ok(true), ..idle() }).unwrap().builds);
        // Half deleted already: finished, unless something works there again.
        assert_eq!(stay(Facts { half_deleted: true, holders: Ok(true), launched_apps: true, ..idle() }), None);
        assert!(stay(Facts { half_deleted: true, at_work: Some("a program of it runs"), ..idle() }).is_some());
    }

    /// On a nearly full disk the limits are shorter, for the chat as for the folder.
    #[test]
    fn a_full_disk_shortens_what_counts_as_in_use() {
        let facts = Facts { chat_idle_s: 13.0 * 3600.0, ..idle() };
        assert!(why_it_stays(&keep::rules(u64::MAX), &facts).is_some());
        assert_eq!(why_it_stays(&keep::rules(0), &facts), None);
    }

    fn body_of(head: &str) -> &'static str {
        let source = include_str!("sweep.rs");
        let body = &source[source.find(head).unwrap_or_else(|| panic!("{head} not found"))..];
        &body[..body.find("\n}\n").expect("end of the fn")]
    }

    /// The timer ran the full clear: it took the chat's stacks, pods and clusters down.
    #[test]
    fn a_round_never_clears_and_looks_again_before_each_delete() {
        let source = include_str!("sweep.rs");
        let code = &source[..source.find("#[cfg(test)]").unwrap()];
        for never in ["clear(api", "clear_containers(", "Why::Clear)", "clear_live("] {
            assert!(!code.contains(never), "{never}");
        }
        let prune = body_of("pub(crate) async fn prune(");
        let (code, again, gone) = (prune.find("unsaved(&id).await").unwrap(), prune.rfind("unused(&seen).await").unwrap(), prune.find("remove(api, &id").unwrap());
        assert!(code < again && again < gone, "{prune}");
        let remove = body_of("async fn remove(");
        assert!(remove.contains("teardown::Why::Unused)") && remove.find("teardown::chat(").unwrap() < remove.find("paths::remove_tree(").unwrap());
        assert!(remove.contains("if chat_gone {\n        teardown::forget_choices(id).await;"), "a living chat keeps its saved variables");
        // Nothing but this module takes a sandbox nobody asked to clear.
        assert!(include_str!("../api/health.rs").contains("crate::sandbox::prune(api).await"));
        assert!(include_str!("mod.rs").contains("sweep::now_and_then(api).await;"));
    }
}
