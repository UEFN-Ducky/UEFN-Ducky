//! Where plans are kept (`plans.py` load/save, list, templates): the `plans` table of
//! ducky.db, one edit of a plan at a time across every process.

use std::collections::HashMap;
use std::fs::File;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::hooks::{self, Caller};
use super::rules::Actor;
use super::team;
use super::tree::{self, cut, flatten, id, nodes_of, normalize_doc, s, safe_id, status, Doc};
use crate::api::Api;
use crate::store::plans::{self as repo, ONE_LIST_PROJECT, TEMPLATE_PROJECT};
use crate::store::{importers, kv};
use crate::store::pyjson::truthy;

pub type Res<T> = Result<T, String>;

pub const BUSY: &str = "another seat is saving this plan right now: send the same edit again";
const EDIT_WAIT: Duration = Duration::from_secs(30);
/// One whole edit, once it has its turn.
const EDIT_LIMIT: Duration = Duration::from_secs(180);
pub const TOO_LONG: &str = "this plan edit did not end in 3 minutes and may have been saved: read the plan with ducky_get_plan, and send the edit again only if it is not there";
/// What a save does beside saving (mail, seats, the windows). Past it the save answers without.
const BESIDE_LIMIT: Duration = Duration::from_secs(45);
const NOTES_MAX: usize = 2048;
pub const DEMO_TEMPLATE_ID: &str = "demo-getting-started";
pub const VERIFY_LOOP_TEMPLATE_ID: &str = "verify-loop";

fn failed(err: crate::store::Error) -> String {
    err.0
}

async fn db(api: &Api) -> Res<&crate::store::Store> {
    api.repos.store().await.map_err(failed)
}

fn get<'a>(doc: &'a Doc, key: &str) -> &'a Value {
    doc.get(key).unwrap_or(&Value::Null)
}

fn nodes_mut(doc: &mut Doc) -> Option<&mut Vec<Value>> {
    doc.get_mut("nodes").and_then(Value::as_array_mut)
}

// --------------------------------------------------------------------------- readiness

/// `store.switch.use_db("plans")` said no: this install keeps plans in files.
fn files_backend() -> bool {
    let env = |name: &str| std::env::var(name).unwrap_or_default().trim().to_lowercase();
    let one = env("DUCKY_STORE_BACKEND_PLANS");
    if one.is_empty() { env("DUCKY_STORE_BACKEND") == "files" } else { one == "files" }
}

/// Old plan files the first read folds in (`importers::phase4::ensure_project`).
#[allow(clippy::disallowed_methods)]
fn legacy_plans(dot: &Path) -> bool {
    let json = |entry: std::fs::DirEntry| entry.path().is_file() && entry.path().extension().is_some_and(|ext| ext == "json");
    dot.join("tasks").is_dir() || std::fs::read_dir(dot.join("plans")).is_ok_and(|mut it| it.any(|e| e.is_ok_and(json)))
}

/// Before a read of the plans: `root`'s old `.ducky/plans` and `.ducky/tasks` are in
/// ducky.db, and its plans in the one list. The sweep at start does the recent projects; a
/// project added since is folded in here.
async fn ready(api: &Api, root: &str) -> Res<()> {
    if files_backend() {
        return Err("plans are kept in files here (DUCKY_STORE_BACKEND)".into());
    }
    let root = root.trim();
    if root.is_empty() {
        return Ok(());
    }
    let flag = format!("imported:project_dotducky:{}", crate::api::project_paths::project_slug(root));
    let store = db(api).await?;
    if kv::meta_get(store, flag).await.map_err(failed)?.is_some() {
        return Ok(());
    }
    let dot = Path::new(root).join(".ducky");
    if tokio::task::spawn_blocking(move || legacy_plans(&dot)).await.unwrap_or(true) {
        importers::phase4::ensure_project(store, api.repos.data_dir(), root).await.map_err(failed)?;
        repo::merge_into_one_list(store).await.map_err(failed)?;
    }
    Ok(())
}

fn templates_dir(api: &Api) -> PathBuf {
    api.repos.data_dir().join("plan_templates")
}

async fn templates_ready(api: &Api) -> Res<()> {
    if files_backend() {
        return Err("plans are kept in files here (DUCKY_STORE_BACKEND)".into());
    }
    let store = db(api).await?;
    if kv::meta_get(store, "imported:plan_templates".into()).await.map_err(failed)?.is_none() {
        let old = templates_dir(api);
        if tokio::task::spawn_blocking(move || old.exists()).await.unwrap_or(true) {
            importers::ensure(store, api.repos.data_dir(), "plan_templates").await.map_err(failed)?;
        }
    }
    Ok(())
}

// --------------------------------------------------------------------------- one edit at a time

static GATES: LazyLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> = LazyLock::new(Mutex::default);

/// `held_file_lock`: `locks/<name>.lock`. Some(None): no lock file, run without it
/// (as Python does); None: another holder kept it for `wait`.
#[allow(clippy::disallowed_methods)]
fn hold(path: &Path, wait: Duration) -> Option<Option<File>> {
    if let Some(folder) = path.parent() {
        let _ = std::fs::create_dir_all(folder);
    }
    let Ok(file) = std::fs::OpenOptions::new().create(true).append(true).read(true).open(path) else { return Some(None) };
    let deadline = Instant::now() + wait;
    loop {
        match file.try_lock() {
            Ok(()) => return Some(Some(file)),
            Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            Err(std::fs::TryLockError::WouldBlock) => return None,
            Err(std::fs::TryLockError::Error(_)) => return Some(None),
        }
    }
}

/// This edit's turn on its plan. One save that hangs must not hold every later edit with it:
/// past `wait` the caller hears [`BUSY`] and sends the same edit again (Dec 26 2026: 29 ticks
/// of one plan waited over 5 min).
async fn my_turn(gate: &tokio::sync::Mutex<()>, wait: Duration) -> Res<tokio::sync::MutexGuard<'_, ()>> {
    tokio::time::timeout(wait, gate.lock()).await.map_err(|_| BUSY.to_string())
}

/// `edit`'s answer, or [`TOO_LONG`] past `limit`: a save that hangs gives its turn back.
async fn in_time<T>(edit: impl Future<Output = Res<T>>, limit: Duration) -> Res<T> {
    tokio::time::timeout(limit, edit).await.unwrap_or_else(|_| Err(TOO_LONG.into()))
}

/// `work` a save does beside saving, or None past [`BESIDE_LIMIT`], written down in the error
/// list. The plan is saved by then: what is left out is a nudge or a seat's start, which the
/// team keeper's next pass makes up for.
async fn beside<T>(api: &Api, what: &str, work: impl Future<Output = T>) -> Option<T> {
    let done = tokio::time::timeout(BESIDE_LIMIT, work).await.ok();
    if done.is_none() {
        let said = format!("After a plan was saved, {what} did not end in {} s.", BESIDE_LIMIT.as_secs());
        crate::api::reports::record_error(api, "plan_after_save", &said).await;
    }
    done
}

/// `_serialize_plan_edit`: read, check, change and save `key`'s plan one call at a time,
/// in this process and against Python's (the same lock file).
async fn one_at_a_time<T>(api: &Api, key: &str, edit: impl Future<Output = Res<T>>) -> Res<T> {
    let gate = GATES.lock().unwrap_or_else(|e| e.into_inner()).entry(key.to_string()).or_default().clone();
    let _turn = my_turn(&gate, EDIT_WAIT).await?;
    let rest = key.split_once(':').map_or(key, |(_, rest)| rest).replace(':', "-");
    let path = api.repos.data_dir().join("locks").join(format!("plan-{}.lock", cut(&safe_id(&rest, ""), 120)));
    let held = tokio::task::spawn_blocking(move || hold(&path, EDIT_WAIT)).await.map_err(|_| "the plan lock panicked".to_string())?;
    let Some(held) = held else { return Err(BUSY.into()) };
    let out = in_time(Box::pin(edit), EDIT_LIMIT).await;
    drop(held);
    out
}

fn plan_key(chat_id: &str) -> String {
    format!("plan:{ONE_LIST_PROJECT}:{}", safe_id(chat_id, ""))
}

/// ponytail: Python resolves the folder (symlinks, case); this is the path as given.
fn template_key(api: &Api, template_id: &str) -> String {
    format!("plan-template:{}:{}", templates_dir(api).display(), safe_id(template_id, ""))
}

// --------------------------------------------------------------------------- notes

#[allow(clippy::disallowed_methods)]
fn write_note(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder)?;
    }
    std::fs::write(path, text)
}

/// `_cap_notes`: a step's notes, at most 2 KB; longer notes are saved whole as a note
/// file and linked.
pub async fn cap_notes(api: &Api, doc: &Doc, node_id: &str, text: &str, root: &str) -> Res<String> {
    let text = text.trim().to_string();
    if text.len() <= NOTES_MAX || s(get(doc, "kind")) == "template" {
        return Ok(text);
    }
    let plan_dir = safe_id(&s(get(doc, "id")), "plan");
    let name = format!("{}.md", safe_id(node_id, "step"));
    let root = root.trim();
    let (path, shown) = if root.is_empty() {
        let path = api.repos.data_dir().join("plan_notes").join(&plan_dir).join(&name);
        let shown = path.to_string_lossy().replace('\\', "/");
        (path, shown)
    } else {
        (Path::new(root).join(".ducky").join("plans").join(&plan_dir).join("notes").join(&name), format!(".ducky/plans/{plan_dir}/notes/{name}"))
    };
    let whole = text.clone();
    tokio::task::spawn_blocking(move || write_note(&path, &whole)).await.map_err(|_| "writing the notes panicked".to_string())?.map_err(|e| e.to_string())?;
    let link = format!("\n\n…full notes: {shown}");
    let mut end = NOTES_MAX.saturating_sub(link.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    Ok(format!("{}{link}", text[..end].trim_end()))
}

// --------------------------------------------------------------------------- chat plans

/// The chat's stored plan as it is: never healed or saved, for readers a save runs.
pub async fn stored_plan(api: &Api, chat_id: &str) -> Res<Option<Value>> {
    Ok(repo::plan_get(db(api).await?, ONE_LIST_PROJECT.into(), safe_id(chat_id, "")).await.map_err(failed)?.filter(Value::is_object))
}

/// `load_plan`: the chat's plan, a mangled one healed and saved again.
pub async fn load_plan(api: &Api, chat_id: &str, root: &str) -> Res<Option<Doc>> {
    let key = safe_id(chat_id, "");
    if key.is_empty() {
        return Ok(None);
    }
    ready(api, root).await?;
    let Some(data) = repo::plan_get(db(api).await?, ONE_LIST_PROJECT.into(), key).await.map_err(failed)?.filter(Value::is_object) else {
        return Ok(None);
    };
    let before_overview = s(&data["overview"]).to_lowercase();
    let before_empty = data["nodes"].as_array().is_none_or(Vec::is_empty);
    let mut doc = normalize_doc(&data, "project");
    let healed = (before_empty && !nodes_of(&Value::Object(doc.clone())).is_empty())
        || (before_overview.contains("<parameter") && !s(get(&doc, "overview")).to_lowercase().contains("<parameter"));
    if healed {
        return Ok(Some(save_plan(api, doc.clone(), root, &Caller::default()).await.unwrap_or(doc)));
    }
    if let Some(nodes) = nodes_mut(&mut doc) {
        tree::rollup(nodes);
    }
    Ok(Some(doc))
}

/// `save_plan`: check new owners, stamp, roll up, keep the lead's reports, then tell the
/// owners' chats to re-read their part.
pub async fn save_plan(api: &Api, plan: Doc, root: &str, caller: &Caller) -> Res<Doc> {
    let mut plan = normalize_doc(&Value::Object(plan), "project");
    let chat_id = s(get(&plan, "chat_id")).trim().to_string();
    if chat_id.is_empty() {
        return Err("chat_id required".into());
    }
    ready(api, root).await?;
    let key = safe_id(&chat_id, "");
    let stored = repo::plan_get(db(api).await?, ONE_LIST_PROJECT.into(), key.clone()).await.map_err(failed)?;
    let previous = Value::Object(normalize_doc(&stored.filter(Value::is_object).unwrap_or(json!({})), "project"));
    let held: HashMap<String, String> = flatten(nodes_of(&previous)).into_iter().map(|n| (id(n), s(&n["assignee"]))).collect();
    let plan_value = Value::Object(plan.clone());
    let assigned: Vec<(String, String, bool)> = flatten(nodes_of(&plan_value))
        .into_iter()
        .filter(|n| truthy(&n["assignee"]) && held.get(&id(n)) != Some(&s(&n["assignee"])))
        .map(|n| (id(n), s(&n["assignee"]), s(&n["kind"]) == "subplan" && tree::children(n).is_empty()))
        .collect();
    for (node_id, assignee, empty_section) in assigned {
        // A sub plan only starts once its steps exist; a plain step is assignable as is.
        if empty_section {
            return Err(format!("sub plan `{node_id}` has no steps. Add its steps first, then assign it."));
        }
        if team::chat(api, &assignee).await.is_none() {
            return Err("assignee must identify an existing chat or group".into());
        }
    }
    plan.insert("updated_at".into(), json!(crate::store::now()));
    if let Some(nodes) = nodes_mut(&mut plan) {
        tree::rollup(nodes);
    }
    // The lead's own open/finished stands as given.
    if !plan.shift_remove("_status_set").is_some_and(|set| truthy(&set)) {
        tree::roll_status(&mut plan);
    }
    let after = Value::Object(plan.clone());
    let reports = hooks::completion_reports(&previous, &after, caller);
    let was: HashMap<String, String> = flatten(nodes_of(&previous)).into_iter().map(|n| (id(n), status(n))).collect();
    let started = flatten(nodes_of(&after)).into_iter().any(|n| status(n) == "in_progress" && was.get(&id(n)).map(String::as_str) != Some("in_progress"));
    let mut team_reports = if started { Vec::new() } else { previous["team_reports"].as_array().cloned().unwrap_or_default() };
    team_reports.extend(reports.iter().cloned());
    let skip = team_reports.len().saturating_sub(20);
    team_reports.drain(..skip);
    plan.insert("team_reports".into(), Value::Array(team_reports));
    repo::plan_put(db(api).await?, ONE_LIST_PROJECT.into(), key.clone(), "project".into(), Value::Object(plan.clone())).await.map_err(failed)?;
    // The save answers with this plan: Python's hooks change it after its save returned.
    let saved = plan.clone();
    let written = Value::Object(plan.clone());
    let after = Box::pin(super::after::after_save(api, &previous, &written, &reports, caller));
    let next = beside(api, "the work for its team", after).await.unwrap_or_default();
    if !next.points.is_empty() || !next.assign.is_empty() {
        // Python adds each point with `plans.add_node` and assigns each seat with
        // `ducky_plan_update_node`; this call holds the plan's lock, so both land here.
        let now = crate::store::now();
        if let Some(nodes) = nodes_mut(&mut plan) {
            for (node_id, conv_id) in &next.assign {
                assign(nodes, node_id, conv_id, now);
            }
        }
        for point in next.points.iter().filter_map(|(content, body)| super::after::lead_point(content, body)) {
            let _ = super::rules::add_node(&mut plan, point, "", None, None, &Actor::default(), now);
        }
        // Each of those is a save of its own: the todos and the rolled-up statuses follow.
        plan = normalize_doc(&Value::Object(plan), "project");
        tree::roll_status(&mut plan);
        plan.insert("updated_at".into(), json!(crate::store::now()));
        repo::plan_put(db(api).await?, ONE_LIST_PROJECT.into(), key, "project".into(), Value::Object(plan.clone())).await.map_err(failed)?;
        push_plan_updated(api, &plan);
    }
    let plan = Value::Object(plan);
    let told = Box::pin(async {
        tell_owners(api, &previous, &plan).await;
        crate::agent::teams::keep::keep_members(api, &plan).await;
    });
    beside(api, "telling its owners", told).await;
    Ok(saved)
}

/// A started seat's sub plan: its assignee, and the nudge a re-assignment stamps.
fn assign(nodes: &mut [Value], node_id: &str, conv_id: &str, now: f64) -> bool {
    for node in nodes {
        if id(node) == node_id {
            node["assignee"] = json!(conv_id);
            if !tree::is_done(&status(node)) {
                node["nudged_at"] = json!(now);
            }
            return true;
        }
        if node["children"].as_array_mut().is_some_and(|kids| assign(kids, node_id, conv_id, now)) {
            return true;
        }
    }
    false
}

/// `_push_assignment_invalidated`.
/// ponytail: Python reads the island's chats; every chat of the account is a superset.
async fn tell_owners(api: &Api, before: &Value, after: &Value) {
    let chats = team::all_chats(api).await;
    let events = hooks::assignment_events(before, after, &chats);
    if !events.is_empty() {
        api.publish(events);
    }
}

/// `push_plan_updated`: the windows show the plan again.
pub fn push_plan_updated(api: &Api, plan: &Doc) {
    let plan = Value::Object(plan.clone());
    api.publish(vec![json!({"type": "plan_updated", "conv_id": s(&plan["chat_id"]), "progress": tree::progress(&plan), "plan": plan})]);
}

/// What a new plan is made of.
#[derive(Clone, Debug, Default)]
pub struct NewPlan {
    pub title: String,
    pub overview: String,
    pub body_markdown: String,
    pub nodes: Option<Value>,
    pub todos: Option<Value>,
    pub template_id: Option<String>,
}

/// `create_plan`. `team_check`: refuse a second plan for a chat on its team's plan
/// (the person may make one).
pub async fn create_plan(api: &Api, chat_id: &str, new: NewPlan, root: &str, team_check: bool) -> Res<Doc> {
    let cid = chat_id.trim();
    if cid.is_empty() {
        return Err("chat_id required".into());
    }
    if team_check {
        team::refuse_if_on_team_plan(api, cid, root).await?;
        team::refuse_if_lead_has_no_plan(api, cid, root).await?;
    }
    let (overview, nodes, _) = tree::scrub_overview(&new.overview, new.nodes.as_ref().unwrap_or(&Value::Null));
    let roots = if nodes.is_null() { tree::todos_to_nodes(new.todos.as_ref().unwrap_or(&json!([]))) } else { tree::normalize_nodes(&nodes) };
    let title = if new.title.is_empty() { "Plan".to_string() } else { new.title };
    let template_id = new.template_id.map(|t| t.trim().to_string()).filter(|t| !t.is_empty());
    let now = crate::store::now();
    let plan = json!({
        "id": tree::new_id(12),
        "kind": "project",
        "chat_id": cid,
        "title": cut(title.trim(), 200),
        "overview": overview.trim(),
        "body_markdown": new.body_markdown.trim(),
        "nodes": roots,
        "template_id": template_id,
        "created_at": now,
        "updated_at": now,
        "status": "open",
    });
    save_plan(api, plan.as_object().cloned().unwrap_or_default(), root, &Caller::default()).await
}

/// `update_plan`, one at a time with the plan's other edits.
pub async fn update_plan(api: &Api, chat_id: &str, edit: super::rules::PlanEdit, root: &str) -> Res<Doc> {
    let cid = chat_id.trim().to_string();
    one_at_a_time(api, &plan_key(&cid), async {
        if cid.is_empty() {
            return Err("chat_id required".to_string());
        }
        let Some(mut plan) = load_plan(api, &cid, root).await? else { return Err(team::no_plan_error(api, &cid, root).await) };
        super::rules::update_plan(&mut plan, edit, &Actor::default())?;
        save_plan(api, plan, root, &Caller::default()).await
    })
    .await
}

/// A step edit (`add_node`, `update_node`, `delete_node`, `move_node`): it lands in the
/// plan that holds `step` (the chat's own, else its team's), or in a template.
pub async fn edit_step<F, Fut>(api: &Api, chat_id: &str, step: &str, template_id: &str, root: &str, edit: F) -> Res<Doc>
where
    F: FnOnce(Doc, Actor) -> Fut,
    Fut: Future<Output = Res<Doc>>,
{
    let tid = template_id.trim();
    if !tid.is_empty() {
        return one_at_a_time(api, &template_key(api, tid), async {
            let doc = load_template(api, tid).await?.ok_or("template not found")?;
            save_template(api, edit(doc, Actor::default()).await?).await
        })
        .await;
    }
    let me = chat_id.trim();
    let target = team::edit_target(api, me, step, root).await?;
    let actor = Actor { chat: me.to_string(), ids: team::chat_and_group_ids(api, me).await, ..Actor::default() };
    one_at_a_time(api, &plan_key(&target), async {
        if target.is_empty() {
            return Err("chat_id or template_id required".to_string());
        }
        let Some(doc) = load_plan(api, &target, root).await? else { return Err(team::no_plan_error(api, &target, root).await) };
        save_plan(api, edit(doc, actor).await?, root, &Caller::default()).await
    })
    .await
}

/// `list_plans`: every chat plan (they follow their duckies, not a project), newest first.
pub async fn list_plans(api: &Api, root: &str) -> Res<Vec<Value>> {
    let root = root.trim();
    ready(api, root).await?;
    let docs = repo::plan_docs(db(api).await?, ONE_LIST_PROJECT.into(), "project".into()).await.map_err(failed)?;
    let titles = team::chat_titles(api).await;
    let project_name = if root.is_empty() {
        "No project".to_string()
    } else {
        Path::new(root).file_name().map_or_else(|| root.to_string(), |name| name.to_string_lossy().into_owned())
    };
    let mut rows = Vec::new();
    for (stem, data) in docs {
        let doc = Value::Object(normalize_doc(&data, "project"));
        let chat_id = or(&doc["chat_id"], &stem).trim().to_string();
        if chat_id.is_empty() {
            continue;
        }
        let title = cut(or(&doc["title"], "Plan").trim(), 200);
        rows.push(json!({
            "chat_id": chat_id,
            "plan_id": s(&doc["id"]),
            "kind": "project",
            "title": if title.is_empty() { "Plan".to_string() } else { title },
            "overview": cut(s(&doc["overview"]).trim(), 240),
            "progress": tree::progress(&doc),
            "updated_at": tree::stamp(&doc, "updated_at", "created_at"),
            "created_at": tree::stamp(&doc, "created_at", "created_at"),
            "status": or(&doc["status"], "open"),
            "template_id": doc["template_id"],
            "nodes": nodes_of(&doc),
            "team_reports": doc["team_reports"].as_array().cloned().unwrap_or_default(),
            "project_root": root,
            "project_name": project_name,
            "chat_title": titles.get(&chat_id).cloned().unwrap_or_default(),
        }));
    }
    sort_newest_first(&mut rows);
    Ok(rows)
}

fn sort_newest_first(rows: &mut [Value]) {
    rows.sort_by(|a, b| tree::stamp(b, "updated_at", "updated_at").total_cmp(&tree::stamp(a, "updated_at", "updated_at")));
}

/// `delete_plan`.
pub async fn delete_plan(api: &Api, chat_id: &str, root: &str) -> Res<bool> {
    let cid = chat_id.trim();
    if cid.is_empty() {
        return Err("chat_id required".into());
    }
    let previous = load_plan(api, cid, root).await?.map_or(json!({}), Value::Object);
    let deleted = repo::plan_delete(db(api).await?, ONE_LIST_PROJECT.into(), safe_id(cid, "")).await.map_err(failed)?;
    if deleted {
        tell_owners(api, &previous, &json!({"chat_id": cid})).await;
        crate::agent::teams::keep::forget(cid);
    }
    Ok(deleted)
}

fn fresh_nodes(doc: &Doc) -> Value {
    Value::Array(tree::reset_statuses(&tree::normalize_nodes(get(doc, "nodes"))))
}

fn or(value: &Value, default: &str) -> String {
    let text = s(value);
    if text.is_empty() { default.to_string() } else { text }
}

/// `copy_plan`: the plan on another chat, every step pending again.
pub async fn copy_plan(api: &Api, source: &str, dest: &str, source_root: &str, dest_root: &str) -> Res<Doc> {
    let src = load_plan(api, source, source_root).await?.ok_or("plan not found")?;
    let new = NewPlan {
        title: or(get(&src, "title"), "Plan"),
        overview: s(get(&src, "overview")),
        body_markdown: s(get(&src, "body_markdown")),
        nodes: Some(fresh_nodes(&src)),
        ..NewPlan::default()
    };
    create_plan(api, dest, new, dest_root, true).await
}

// --------------------------------------------------------------------------- templates

/// `load_template`.
pub async fn load_template(api: &Api, template_id: &str) -> Res<Option<Doc>> {
    let safe = safe_id(template_id, "");
    if safe.is_empty() {
        return Ok(None);
    }
    templates_ready(api).await?;
    let Some(data) = repo::plan_get(db(api).await?, TEMPLATE_PROJECT.into(), safe).await.map_err(failed)?.filter(Value::is_object) else {
        return Ok(None);
    };
    let mut doc = normalize_doc(&data, "template");
    let tid = or(get(&doc, "id"), template_id).trim().to_string();
    doc.insert("id".into(), json!(tid));
    doc.insert("chat_id".into(), json!(""));
    Ok(Some(doc))
}

/// `save_template`: a blueprint, every step pending.
pub async fn save_template(api: &Api, doc: Doc) -> Res<Doc> {
    let mut plan = normalize_doc(&Value::Object(doc), "template");
    let tid = s(get(&plan, "id")).trim().to_string();
    if tid.is_empty() {
        return Err("template id required".into());
    }
    let nodes = Value::Array(tree::reset_statuses(nodes_of(&Value::Object(plan.clone()))));
    for (key, value) in [("id", json!(tid)), ("chat_id", json!("")), ("template_id", Value::Null), ("updated_at", json!(crate::store::now())), ("nodes", nodes), ("status", json!("template"))] {
        plan.insert(key.into(), value);
    }
    templates_ready(api).await?;
    repo::plan_put(db(api).await?, TEMPLATE_PROJECT.into(), safe_id(&tid, ""), "template".into(), Value::Object(plan.clone())).await.map_err(failed)?;
    Ok(plan)
}

/// `create_template`.
pub async fn create_template(api: &Api, title: &str, overview: &str, body_markdown: &str, nodes: Option<&Value>, todos: Option<&Value>) -> Res<Doc> {
    let roots = match nodes {
        Some(nodes) => tree::normalize_nodes(nodes),
        None => tree::todos_to_nodes(todos.unwrap_or(&json!([]))),
    };
    let title = if title.is_empty() { "Plan template" } else { title };
    let now = crate::store::now();
    let doc = json!({
        "id": tree::new_id(12), "kind": "template", "title": cut(title.trim(), 200), "overview": overview.trim(),
        "body_markdown": body_markdown.trim(), "nodes": roots, "created_at": now, "updated_at": now, "status": "template",
    });
    save_template(api, doc.as_object().cloned().unwrap_or_default()).await
}

/// `update_template`; None = not sent.
pub async fn update_template(api: &Api, template_id: &str, title: Option<String>, overview: Option<String>, body_markdown: Option<String>, nodes: Option<&Value>) -> Res<Doc> {
    let mut doc = load_template(api, template_id.trim()).await?.ok_or("template not found")?;
    if let Some(title) = title {
        let title = if title.is_empty() { "Plan template".to_string() } else { title };
        doc.insert("title".into(), json!(cut(title.trim(), 200)));
    }
    if let Some(overview) = overview {
        doc.insert("overview".into(), json!(overview.trim()));
    }
    if let Some(body) = body_markdown {
        doc.insert("body_markdown".into(), json!(body.trim()));
    }
    if let Some(nodes) = nodes {
        doc.insert("nodes".into(), Value::Array(tree::normalize_nodes(nodes)));
    }
    save_template(api, doc).await
}

fn seed(template_id: &str, title: &str, overview: &str, nodes: Value) -> Doc {
    let now = crate::store::now();
    let doc = json!({"id": template_id, "kind": "template", "title": title, "overview": overview, "body_markdown": "", "nodes": nodes, "created_at": now, "updated_at": now, "status": "template"});
    doc.as_object().cloned().unwrap_or_default()
}

fn step(id: &str, content: &str) -> Value {
    json!({"id": id, "content": content, "status": "pending", "kind": "step", "children": []})
}

fn section(id: &str, content: &str, only: Value) -> Value {
    json!({"id": id, "content": content, "status": "pending", "kind": "subplan", "children": [only]})
}

/// `ensure_demo_plan_template` and `ensure_verify_loop_template`: seeded once.
async fn ensure_seeds(api: &Api) -> Res<()> {
    let plain = |id: &str, content: &str| json!({"id": id, "content": content, "status": "pending", "children": []});
    let seeds = [
        seed(DEMO_TEMPLATE_ID, "Getting started", "A short demo plan — open Settings, pick a Ducky, start a chat.", json!([
            plain("open-settings", "Open Settings"), plain("pick-ducky", "Pick a Ducky"), plain("start-chat", "Start a chat"),
        ])),
        seed(VERIFY_LOOP_TEMPLATE_ID, "Verify loop", "Diagnose → Fix → Verify. The Verify leaf names a check tool.", json!([
            section("diagnose", "Diagnose — inspect the failure", step("d1", "Read errors / census (workspace_list_verse_errors)")),
            section("fix", "Fix — apply the smallest change", step("f1", "Edit files or wire the device")),
            section("verify", "Verify — run the check tool", step("v1", "Verify: workspace_compile_verse / get_verse_editables / verse_test_run (Done-when: check tool ok)")),
        ])),
    ];
    for doc in seeds {
        if load_template(api, &s(get(&doc, "id"))).await?.is_none() {
            save_template(api, doc).await?;
        }
    }
    Ok(())
}

/// `list_templates`, newest first.
pub async fn list_templates(api: &Api) -> Res<Vec<Value>> {
    ensure_seeds(api).await?;
    let docs = repo::plan_docs(db(api).await?, TEMPLATE_PROJECT.into(), "template".into()).await.map_err(failed)?;
    let mut rows = Vec::new();
    for (stem, data) in docs {
        let doc = Value::Object(normalize_doc(&data, "template"));
        let tid = or(&doc["id"], &stem).trim().to_string();
        if tid.is_empty() {
            continue;
        }
        let title = cut(or(&doc["title"], "Plan template").trim(), 200);
        rows.push(json!({
            "template_id": tid,
            "plan_id": tid,
            "kind": "template",
            "title": if title.is_empty() { "Plan template".to_string() } else { title },
            "overview": cut(s(&doc["overview"]).trim(), 240),
            "updated_at": tree::stamp(&doc, "updated_at", "created_at"),
            "created_at": tree::stamp(&doc, "created_at", "created_at"),
            "status": "template",
            "nodes": nodes_of(&doc),
            "node_count": flatten(nodes_of(&doc)).len(),
        }));
    }
    sort_newest_first(&mut rows);
    Ok(rows)
}

/// `delete_template`.
pub async fn delete_template(api: &Api, template_id: &str) -> Res<bool> {
    let tid = template_id.trim();
    if tid.is_empty() {
        return Err("template_id required".into());
    }
    templates_ready(api).await?;
    repo::plan_delete(db(api).await?, TEMPLATE_PROJECT.into(), safe_id(tid, "")).await.map_err(failed)
}

/// `instantiate_template`: a snapshot of the template as the chat's plan.
pub async fn instantiate_template(api: &Api, template_id: &str, chat_id: &str, root: &str) -> Res<Doc> {
    let src = load_template(api, template_id).await?.ok_or("template not found")?;
    let new = NewPlan {
        title: or(get(&src, "title"), "Plan"),
        overview: s(get(&src, "overview")),
        body_markdown: s(get(&src, "body_markdown")),
        nodes: Some(fresh_nodes(&src)),
        todos: None,
        template_id: Some(or(get(&src, "id"), template_id)),
    };
    create_plan(api, chat_id, new, root, true).await
}

/// `save_plan_as_template`.
pub async fn save_plan_as_template(api: &Api, chat_id: &str, root: &str) -> Res<Doc> {
    let src = load_plan(api, chat_id, root).await?.ok_or("plan not found")?;
    let nodes = Value::Array(tree::normalize_nodes(get(&src, "nodes")));
    create_template(api, &or(get(&src, "title"), "Plan template"), &s(get(&src, "overview")), &s(get(&src, "body_markdown")), Some(&nodes), None).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_edit_behind_a_hung_save_hears_busy_instead_of_waiting_for_good() {
        let gate = tokio::sync::Mutex::new(());
        let hung = my_turn(&gate, Duration::ZERO).await.expect("free");
        assert_eq!(my_turn(&gate, Duration::from_millis(30)).await.err().as_deref(), Some(BUSY));
        drop(hung);
        assert!(my_turn(&gate, Duration::from_millis(30)).await.is_ok(), "the next edit goes on");
    }

    #[tokio::test]
    async fn an_edit_that_never_ends_gives_its_turn_back_and_says_to_read_the_plan() {
        let gate = tokio::sync::Mutex::new(());
        {
            let _turn = my_turn(&gate, Duration::ZERO).await.expect("free");
            let hung = in_time(std::future::pending::<Res<()>>(), Duration::from_millis(30)).await;
            assert_eq!(hung.err().as_deref(), Some(TOO_LONG));
        }
        assert!(my_turn(&gate, Duration::ZERO).await.is_ok(), "the next edit goes on");
        assert_eq!(in_time(async { Ok(7) }, Duration::from_secs(5)).await, Ok(7));
        assert!(BESIDE_LIMIT * 2 < EDIT_LIMIT, "the work beside a save never ends the save itself");
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn a_held_lock_file_is_refused_until_it_is_let_go() {
        let dir = std::env::temp_dir().join(format!("ducky-plan-lock-{}", tree::new_id(8)));
        let path = dir.join("plan-x.lock");
        let first = hold(&path, Duration::ZERO).expect("free").expect("a lock file");
        assert!(hold(&path, Duration::from_millis(120)).is_none(), "a second holder waits, then is refused");
        drop(first);
        // A process another test forks in parallel shares the lock until it execs: wait a beat.
        assert!(hold(&path, Duration::from_secs(2)).is_some_and(|held| held.is_some()));
        let _ = std::fs::remove_dir_all(dir);
    }
}
