//! The agent tools on skill packs, skill search and project memory
//! (`tools/verse/skill_tool.py`, `tools/panel/panel_skills.py`, `tools/uefn/memory.py`),
//! in `tools::table()`'s shape.
//!
//! The MCP server's calls carry no run selection (Python's context vars are unset there),
//! so `skill_read_subskill` and `skill_search` see every pack, as Python's do.

use std::collections::HashMap;
use std::path::Path;

use serde_json::{json, Map, Value};

use super::{authoring, catalog, discovery, memory, revision, selection, skill_index};
use crate::api::file_kinds::file_name;
use crate::api::project_paths::{documents_dir, normalize, project_slug, Known, UEFN};
use crate::store::chat_messages::Save;
use crate::store::projects;
use crate::search::{indexer, query};
use crate::store::pyjson::{pystr, repr, truthy};
use crate::store::search as repo;
use crate::tools::core::{arg_bool, arg_int, arg_str, error, text, tool_json, REPOS};
use crate::tools::Run;

type Fields = Map<String, Value>;

pub fn tools() -> HashMap<&'static str, Run> {
    HashMap::from([
        ("uefn_skill", (|args, who| Box::pin(uefn_skill(args, who))) as Run),
        ("skill_read_subskill", |args, who| Box::pin(skill_read_subskill(args, who))),
        ("ducky_skills_open_in_studio", |args, who| Box::pin(ducky_skills_open_in_studio(args, who))),
        ("skill_search", |args, who| Box::pin(skill_search(args, who))),
        ("ducky_skills_list_packs", |args, who| Box::pin(ducky_skills_list_packs(args, who))),
        ("ducky_skills_set_pack", |args, who| Box::pin(ducky_skills_set_pack(args, who))),
        ("ducky_skills_create_pack", |args, who| Box::pin(ducky_skills_create_pack(args, who))),
        ("ducky_skills_write_subskill", |args, who| Box::pin(ducky_skills_write_subskill(args, who))),
        ("project_memory_list", |args, who| Box::pin(project_memory_list(args, who))),
        ("project_memory_get", |args, who| Box::pin(project_memory_get(args, who))),
        ("project_memory_save", |args, who| Box::pin(project_memory_save(args, who))),
        ("project_memory_append", |args, who| Box::pin(project_memory_append(args, who))),
        ("project_memory_delete", |args, who| Box::pin(project_memory_delete(args, who))),
    ])
}

/// Whether this call runs here: every one does (a project given by name, a pack set for one
/// chat included).
pub fn runs_here(_name: &str, _args: &Value) -> bool {
    true
}

fn out(v: &Value, args: &Value) -> Value {
    text(tool_json(v, arg_bool(args, "pretty")))
}

async fn on_pass<T: Send + 'static>(work: impl FnOnce(&discovery::Pass) -> T + Send + 'static) -> Result<T, String> {
    let pass = indexer::pass(&REPOS).await;
    tokio::task::spawn_blocking(move || work(&pass)).await.map_err(|_| "skills pass panicked".to_string())
}

async fn settings() -> Fields {
    let Ok(repo) = REPOS.settings().await else { return Fields::new() };
    repo.load_fields().await.unwrap_or_default()
}

/// The panel's `push_ui_event({"type": "skills_changed"})`: an open Skills studio shows
/// what an agent changed without being opened again.
fn notify_changed() {
    if let Some(api) = crate::bridge::island_host::app() {
        changed_on(api);
    }
}

fn changed_on(api: &crate::api::Api) {
    api.publish(vec![json!({"type": "skills_changed"})]);
}

// ------------------------------------------------------------------ skills

/// `uefn_skill`: every installed pack's prompt index (an empty deny-list).
async fn uefn_skill(_args: Value, _who: Value) -> Value {
    // ponytail: no seed per call (Python seeds each time); the app seeds at start.
    match on_pass(|pass| skill_index::build_skill_prompt(pass, &super::selection::Selection::default(), &None, false)).await {
        Ok(prompt) => text(prompt),
        Err(e) => text(format!("ERROR: {e}\nFix: start UEFN-Ducky panel once (syncs skill packs to AppData) or run from repo checkout.")),
    }
}

/// `ducky_skills_open_in_studio`: the panel's Skills studio, on a pack when one is named.
async fn ducky_skills_open_in_studio(args: Value, _who: Value) -> Value {
    let mut params = Fields::new();
    params.insert("route".into(), json!("skills_studio"));
    params.insert("item_id".into(), json!(arg_str(&args, "pack_id").trim()));
    // A window takes a navigate at once; with none open the wait is only how long "no" takes.
    let reply = match crate::bridge::island_host::app() {
        Some(api) => crate::tools::panel::ui::panel_rpc(api, "navigate", params, std::time::Duration::from_secs(10)).await,
        None => json!({"error": "panel not open"}),
    };
    out(&reply, &args)
}

/// `skill_read_subskill`: one file, one `##` section, or a pack's file list.
async fn skill_read_subskill(args: Value, _who: Value) -> Value {
    let pack = ["pack_id", "skill", "pack"].iter().map(|k| arg_str(&args, k)).find(|p| !p.is_empty()).unwrap_or_default().trim().to_string();
    if pack.is_empty() {
        return text(r#"ERROR: pack_id is required, e.g. skill_read_subskill(pack_id="ducky", subskill_id="ai_plugins")"#);
    }
    let sub = Some(arg_str(&args, "subskill_id")).filter(|s| !s.is_empty()).unwrap_or_else(|| arg_str(&args, "subskill"));
    let section = arg_str(&args, "section");
    // ponytail: no seed per call (Python seeds each time); the app seeds at start.
    match on_pass(move |pass| skill_index::skill_read_subskill(pass, &pack, &sub, &section, &[], &None)).await {
        Ok(Ok(body)) => text(body),
        Ok(Err(e)) | Err(e) => text(format!("ERROR: {e}")),
    }
}

/// `_lean`: where a hit is, a snippet and the call that opens it.
fn lean(row: &Value) -> Value {
    let mut out = Fields::new();
    for key in ["tool", "where", "snippet", "read"] {
        if let Some(v) = row.get(key).filter(|v| truthy(v)) {
            out.insert(key.into(), v.clone());
        }
    }
    Value::Object(out)
}

async fn skill_search(args: Value, _who: Value) -> Value {
    let asked = arg_str(&args, "query").trim().to_string();
    if asked.is_empty() {
        return text(tool_json(&json!({"ok": false, "error": "query is required, e.g. skill_search(\"night sky material\")"}), false));
    }
    let want = Some(arg_str(&args, "kind").trim().to_lowercase()).filter(|k| !k.is_empty()).unwrap_or_else(|| "skills".into());
    let limit = match arg_int(&args, "limit") {
        Ok(0) | Err(_) => 5,
        Ok(n) => n.clamp(1, 25),
    } as usize;
    let mut result = Fields::from_iter([("query".to_string(), json!(asked))]);
    let found: Result<(), String> = async {
        let store = REPOS.store().await.map_err(|e| e.0)?;
        let ctx = query::Context { enabled_plugins: Some(indexer::enabled_plugins(&REPOS).await), ..query::Context::default() };
        if matches!(want.as_str(), "skills" | "skill" | "all") {
            let rows = query::search(store, query::Ask::skills(&asked, limit), &ctx).await.map_err(|e| e.0)?;
            result.insert("skills".into(), rows.iter().map(lean).collect());
        }
        if matches!(want.as_str(), "tools" | "tool" | "all") {
            // ponytail: the index's tool rows stand in for Python's live `list_mcp_tools`.
            let names = repo::tool_names(store).await.map_err(|e| e.0)?;
            let mut ask = query::Ask::skills(&asked, limit);
            ask.kinds = query::TOOL_KINDS.map(String::from).to_vec();
            let ctx = query::Context { allowed_tools: Some(names.into_iter().collect()), ..ctx.clone() };
            let rows = query::search(store, ask, &ctx).await.map_err(|e| e.0)?;
            result.insert("tools".into(), rows.iter().map(lean).collect());
        }
        Ok(())
    }
    .await;
    if found.is_err() {
        // The index is a convenience, never a blocker. ponytail: Python names the exception class.
        result.insert("error".into(), json!("search unavailable (error)"));
    }
    let hit = ["skills", "tools"].iter().any(|k| result.get(*k).is_some_and(|v| v.as_array().is_some_and(|a| !a.is_empty())));
    let hint = if hit {
        "Open a hit with its `read` call; read one section before loading whole files."
    } else {
        "No match. Try other words, or list a pack's files with skill_read_subskill(\"<pack_id>\")."
    };
    result.insert("hint".into(), json!(hint));
    out(&Value::Object(result), &args)
}

fn set_pack_scope(args: &Value) -> String {
    Some(arg_str(args, "scope").trim().to_lowercase()).filter(|s| !s.is_empty()).unwrap_or_else(|| "global".into())
}

/// `set_pack_scoped` for `scope="global"`: the default deny-list in the settings.
async fn ducky_skills_set_pack(args: Value, _who: Value) -> Value {
    let (pid, enabled, scope) = (arg_str(&args, "pack_id").trim().to_string(), arg_bool(&args, "enabled"), set_pack_scope(&args));
    let id = pid.clone();
    let known = match on_pass(move |pass| pass.list_pack_ids().contains(&id)).await {
        Ok(known) => known,
        Err(e) => return error("ducky_skills_set_pack", e),
    };
    if !known {
        return out(&json!({"error": format!("skill pack not found: {pid}")}), &args);
    }
    if scope == "chat" {
        let cid = arg_str(&args, "chat_id").trim().to_string();
        if cid.is_empty() {
            return out(&json!({"error": "chat_id required for scope=chat"}), &args);
        }
        return match set_pack_for_chat(pid, enabled, cid).await {
            Ok(v) => {
                if v["ok"] == json!(true) {
                    notify_changed();
                }
                out(&v, &args)
            }
            Err(e) => error("ducky_skills_set_pack", e),
        };
    }
    if scope != "global" {
        return out(&json!({"error": "scope must be global or chat"}), &args);
    }
    let saved = async {
        let repo = REPOS.settings().await.map_err(|e| e.0)?;
        let (fields, origin) = repo.load_fields_versioned().await.map_err(|e| e.0)?;
        let mut denied: Vec<String> = fields.get("default_disabled_packs").and_then(Value::as_array).map(|a| a.iter().map(pystr).collect()).unwrap_or_default();
        if enabled {
            denied.retain(|p| *p != pid);
        } else if !denied.contains(&pid) {
            denied.push(pid.clone());
        }
        let new = Fields::from_iter([("default_disabled_packs".to_string(), json!(denied))]);
        let defaults = Fields::from_iter([("default_disabled_packs".to_string(), json!([]))]);
        repo.save_fields(new, defaults, Some(origin)).await.map_err(|e| e.0)?;
        Ok::<_, String>(denied)
    };
    match saved.await {
        Ok(denied) => {
            notify_changed();
            out(&json!({"ok": true, "pack_id": pid, "enabled": enabled, "scope": "global", "default_disabled_packs": denied}), &args)
        }
        Err(e) => error("ducky_skills_set_pack", e),
    }
}

/// `set_pack_scoped` for `scope="chat"` (`set_conversation_disabled_packs`): the chat's own
/// deny-list, its frozen skill index rebuilt and its prompt cache dropped.
/// ponytail: the stored chat is saved back as read (Python saves its coerced `to_dict`).
async fn set_pack_for_chat(pid: String, enabled: bool, cid: String) -> Result<Value, String> {
    let chats = REPOS.chats().await.map_err(|e| e.0)?;
    let who = REPOS.who().await.map_err(|e| e.0)?;
    let Some(Value::Object(mut conv)) = chats.conv_get(who.clone(), cid.clone(), None, false).await.map_err(|e| e.0)? else {
        return Ok(json!({"error": format!("conversation not found: {cid}")}));
    };
    let mut denied: Vec<String> = conv.get("disabled_packs").and_then(Value::as_array).map(|a| a.iter().map(pystr).collect()).unwrap_or_default();
    if enabled {
        denied.retain(|p| *p != pid);
    } else if !denied.contains(&pid) {
        denied.push(pid.clone());
    }
    let subs = conv.get("enabled_subskills").filter(|v| v.is_object()).cloned();
    let (sel, snapshot, rev, answer) = on_pass(move |pass| {
        let installed = pass.list_pack_ids();
        let asked = json!(denied);
        let sel = selection::merge(None, subs.as_ref(), Some(&asked), &installed);
        let answer = selection::merge(None, None, Some(&asked), &installed).disabled_packs;
        let text = skill_index::build_skill_prompt(pass, &sel, &None, false);
        (sel, text, revision::skills_revision(pass), answer)
    })
    .await?;
    let subskills = if sel.enabled_subskills.is_empty() { Value::Null } else { json!(sel.enabled_subskills) };
    for (key, value) in [
        ("disabled_packs", json!(sel.disabled_packs)),
        ("enabled_packs", Value::Null),
        ("enabled_subskills", subskills),
        ("enabled_skills", Value::Null),
        ("skill_snapshot", json!(snapshot)),
        ("skill_snapshot_rev", json!(rev)),
        ("prompt_cache_snapshot", Value::Null),
    ] {
        conv.insert(key.into(), value);
    }
    let project_id = chats.conv_project_id(who.id.clone(), cid.clone()).await.map_err(|e| e.0)?.unwrap_or_else(|| crate::store::plans::ONE_LIST_PROJECT.to_string());
    let save = Save { project_id, doc: conv, messages: None, dirty_from: None, expect_rev: None, base_hashes: None, dirty_rows: Vec::new() };
    chats.conv_save(who, save).await.map_err(|e| e.0)?;
    Ok(json!({"ok": true, "pack_id": pid, "enabled": enabled, "scope": "chat", "chat_id": cid, "disabled_packs": answer}))
}

async fn ducky_skills_list_packs(args: Value, _who: Value) -> Value {
    let denied: Vec<String> = settings().await.get("default_disabled_packs").and_then(Value::as_array).map(|a| a.iter().map(pystr).collect()).unwrap_or_default();
    let packs = match on_pass(|pass| catalog::list_skill_packs(pass, false)).await {
        Ok(packs) => packs,
        Err(e) => return error("ducky_skills_list_packs", e),
    };
    let packs: Vec<Value> = packs
        .into_iter()
        .map(|mut p| {
            let on = !denied.iter().any(|d| Some(d.as_str()) == p["id"].as_str());
            p["default_enabled"] = json!(on);
            p
        })
        .collect();
    out(&json!({"packs": packs}), &args)
}

async fn ducky_skills_create_pack(args: Value, _who: Value) -> Value {
    let [raw, label, description] = ["pack_id", "label", "description"].map(|k| arg_str(&args, k));
    let made = on_pass(move |pass| {
        let pid = authoring::pack_id(&raw)?;
        authoring::create_skill_pack(pass, &pid, &label, &description).map(|dest| (pid, dest))
    })
    .await;
    let result = match made {
        Ok(Ok((pid, dest))) => {
            notify_changed();
            json!({"ok": true, "pack_id": pid, "path": dest.display().to_string()})
        }
        Ok(Err(e)) | Err(e) => json!({"ok": false, "error": e}),
    };
    out(&result, &args)
}

/// `_pack_is_user_owned`: the pack itself is the person's (not Store, shipped or a plugin's).
fn pack_is_user_owned(man: &Fields) -> bool {
    let low = |k: &str| man.get(k).map(pystr).unwrap_or_default().trim().to_lowercase();
    let kind = low("kind");
    if matches!(kind.as_str(), "store" | "bundled" | "plugin") || low("source") == "store" {
        return false;
    }
    low("origin") == "user" || matches!(kind.as_str(), "custom" | "user" | "")
}

/// `write_subskill_tool`: a user sub-skill created or updated; never over Store content.
fn write_subskill(pass: &discovery::Pass, raw_pack: &str, raw_sub: &str, body: &str, label: &str, description: &str) -> Value {
    let (pid, sid) = match (authoring::pack_id(raw_pack), authoring::subskill_id(raw_sub)) {
        (Ok(p), Ok(s)) => (p, s),
        (Err(e), _) | (_, Err(e)) => return json!({"ok": false, "error": e}),
    };
    let Some(man) = pass.load_pack_manifest(&pid) else {
        return json!({"ok": false, "error": format!("skill pack not found: {pid}")});
    };
    let saved = |sid: &str| authoring::save_subskill(pass, &pid, sid, body).map(|p| p.display().to_string());
    if sid == discovery::CORE_ID {
        if !pack_is_user_owned(&man) {
            return json!({"ok": false, "error": "Cannot overwrite Store/bundled/plugin SKILL.md — add a user subskill instead (survives Store updates)"});
        }
        return match saved(&sid) {
            Ok(path) => json!({"ok": true, "pack_id": pid, "subskill_id": sid, "path": path, "origin": "user"}),
            Err(e) => json!({"ok": false, "error": e}),
        };
    }
    if let Some(existing) = catalog::subskills(&man).into_iter().find(|s| s.get("id").map(pystr).as_deref() == Some(sid.as_str())) {
        if existing.get("origin").map(pystr).unwrap_or_default().trim().to_lowercase() != "user" {
            return json!({"ok": false, "error": format!("Subskill {} is store/bundled content — add a new user subskill instead (additive; survives Store updates)", repr(&json!(sid)))});
        }
        return match saved(&sid) {
            Ok(path) => json!({"ok": true, "pack_id": pid, "subskill_id": sid, "path": path, "origin": "user", "updated": true}),
            Err(e) => json!({"ok": false, "error": e}),
        };
    }
    let clean = Some(label.trim().to_string()).filter(|l| !l.is_empty()).unwrap_or_else(|| title_words(&sid.replace('_', " ")));
    let description = if description.is_empty() { clean.clone() } else { description.to_string() };
    let made = authoring::create_subskill(pass, &pid, &sid, &clean, &description, "").map(|p| p.display().to_string());
    let made = match made {
        Ok(path) if !body.trim().is_empty() => saved(&sid).or(Ok(path)),
        other => other,
    };
    match made {
        Ok(path) => json!({"ok": true, "pack_id": pid, "subskill_id": sid, "path": path, "origin": "user", "created": true}),
        Err(e) => json!({"ok": false, "error": e}),
    }
}

/// `str.title()`.
fn title_words(text: &str) -> String {
    let mut out = String::new();
    let mut start = true;
    for c in text.chars() {
        if c.is_alphabetic() {
            if start { out.extend(c.to_uppercase()) } else { out.extend(c.to_lowercase()) }
            start = false;
        } else {
            out.push(c);
            start = true;
        }
    }
    out
}

async fn ducky_skills_write_subskill(args: Value, _who: Value) -> Value {
    let body = args.get("body").map(pystr).unwrap_or_default();
    let [pack, sub, label, description] = ["pack_id", "subskill_id", "label", "description"].map(|k| arg_str(&args, k));
    match on_pass(move |pass| write_subskill(pass, &pack, &sub, &body, &label, &description)).await {
        Ok(result) => {
            if result["ok"] == json!(true) {
                notify_changed();
            }
            out(&result, &args)
        }
        Err(e) => error("ducky_skills_write_subskill", e),
    }
}

// ------------------------------------------------------------------ project memory

fn selected(settings: &Fields) -> String {
    settings.get("uefn_project_root").filter(|v| truthy(v)).map(pystr).unwrap_or_default()
}

/// `_read_root`: a known project's path, name or slug as its folder, else the selected
/// project (what `""` means there). A folder that is none of the person's projects is
/// refused, as Python's is.
async fn memory_root(args: &Value) -> Result<String, String> {
    let given = arg_str(args, "project");
    let key = given.trim().to_string();
    if key.is_empty() {
        return Ok(selected(&settings().await));
    }
    resolve_project(&given, key).await
}

/// `_resolve_project_root_arg` for a name or slug: the first of the person's projects
/// (`list_panel_projects`' rows) whose path, name or slug it is; else the first island that
/// answers to it (its content mount, a GUID no folder is called).
async fn resolve_project(given: &str, key: String) -> Result<String, String> {
    let store = store().await?;
    let fail = |e: crate::store::Error| e.0;
    let known = Known {
        kinds: projects::kinds(store).await.map_err(fail)?.into_iter().collect(),
        opened: projects::opened_rows(store).await.map_err(fail)?.into_iter().map(|(path, _)| path).collect(),
        removed: projects::removed_paths(store).await.map_err(fail)?,
        ..Known::default()
    };
    let current = selected(&settings().await);
    let found = tokio::task::spawn_blocking(move || {
        let known = Known { documents: documents_dir(), ..known };
        let current = normalize(&current);
        let mut paths: Vec<String> = Vec::new();
        for path in known.roots().iter().map(|p| normalize(p)).filter(|p| !p.is_empty()) {
            if !paths.contains(&path) {
                paths.push(path);
            }
        }
        if !current.is_empty() && !paths.contains(&current) {
            paths.insert(0, current);
        }
        let rows: Vec<(String, String)> = paths.into_iter().map(|p| (Some(file_name(&p)).filter(|n| !n.is_empty()).unwrap_or_else(|| p.clone()), p)).collect();
        let (norm_key, low) = (normalize(&key).to_lowercase(), key.to_lowercase());
        let hit = rows.iter().find(|(name, path)| (!norm_key.is_empty() && path.to_lowercase() == norm_key) || name.trim().to_lowercase() == low || project_slug(path).to_lowercase() == low);
        let hit = hit.or_else(|| rows.iter().find(|(_, path)| known.kind(path) == UEFN && crate::bridge::status::is_island_identity(Path::new(path), &key)));
        hit.map(|(_, path)| path.clone()).ok_or_else(|| rows.iter().map(|(name, _)| name.clone()).collect::<Vec<_>>().join(", "))
    })
    .await
    .map_err(|_| "the project lookup stopped".to_string())?;
    found.map_err(|names| format!("Unknown project {}. Known projects: {} — see ducky_list_projects.", repr(&json!(given)), if names.is_empty() { "(none)" } else { names.as_str() }))
}

async fn store() -> Result<&'static crate::store::Store, String> {
    REPOS.store().await.map_err(|e| e.0)
}

async fn project_memory_list(args: Value, _who: Value) -> Value {
    let root = match memory_root(&args).await {
        Ok(r) => r,
        Err(e) => return error("project_memory_list", e),
    };
    let entries = match async { memory::list_entries(store().await?, &root).await }.await {
        Ok(e) => e,
        Err(e) => return error("project_memory_list", e),
    };
    let listed = if entries.is_empty() { json!("(empty — record facts this project's duckies should know with project_memory_save)") } else { json!(entries) };
    out(&json!({"count": entries.len(), "entries": listed}), &args)
}

async fn project_memory_get(args: Value, _who: Value) -> Value {
    let (root, name) = match memory_root(&args).await {
        Ok(r) => (r, arg_str(&args, "name")),
        Err(e) => return error("project_memory_get", e),
    };
    let found: Result<Value, String> = async {
        let store = store().await?;
        match memory::read_entry(store, &name, &root).await? {
            Some(entry) => Ok(Value::Object(entry)),
            None => {
                // An answer, not a failure: models retried a raised miss in a loop.
                let known: Vec<Value> = memory::list_entries(store, &root).await?.iter().take(30).map(|e| e["name"].clone()).collect();
                Ok(json!({"found": false, "name": name, "known": known,
                          "hint": "No entry by that name. Use one of known, or go on without it; asking again won't find it."}))
            }
        }
    }
    .await;
    match found {
        Ok(v) => out(&v, &args),
        Err(e) => error("project_memory_get", e),
    }
}

async fn project_memory_save(args: Value, _who: Value) -> Value {
    let root = match memory_root(&args).await {
        Ok(r) => r,
        Err(e) => return error("project_memory_save", e),
    };
    let [name, content, description, author] = ["name", "content", "description", "author"].map(|k| arg_str(&args, k));
    match async { memory::save_entry(store().await?, &name, &content, &description, &author, &root, None).await }.await {
        Ok(mut saved) => {
            if let Some(map) = saved.as_object_mut() {
                map.insert("ok".into(), json!(true));
            }
            out(&saved, &args)
        }
        Err(e) => error("project_memory_save", e),
    }
}

async fn project_memory_append(args: Value, _who: Value) -> Value {
    let root = match memory_root(&args).await {
        Ok(r) => r,
        Err(e) => return error("project_memory_append", e),
    };
    let said = match appended_text(&args) {
        Ok(said) => said,
        Err(e) => return error("project_memory_append", e),
    };
    let [name, author] = ["name", "author"].map(|k| arg_str(&args, k));
    match async { memory::append_entry(store().await?, &name, &said, &author, "", &root).await }.await {
        Ok(appended) => {
            let mut result = Fields::from_iter([("ok".to_string(), json!(true))]);
            result.extend(appended.as_object().cloned().unwrap_or_default());
            out(&Value::Object(result), &args)
        }
        Err(e) => error("project_memory_append", e),
    }
}

/// The note to append: `text`, else `content` (the name `project_memory_save` uses, which
/// agents carry over), else an error that shows the call.
fn appended_text(args: &Value) -> Result<String, String> {
    let said = ["text", "content"].map(|k| arg_str(args, k)).into_iter().find(|v| !v.trim().is_empty());
    said.ok_or_else(|| "project_memory_append(name, text, author): text is missing (content= works too)".to_string())
}

async fn project_memory_delete(args: Value, _who: Value) -> Value {
    let (root, name) = match memory_root(&args).await {
        Ok(r) => (r, arg_str(&args, "name")),
        Err(e) => return error("project_memory_delete", e),
    };
    match async { memory::delete_entry(store().await?, &name, &root).await }.await {
        Ok(true) => out(&json!({"deleted": name, "ok": true}), &args),
        Ok(false) => error("project_memory_delete", format!("No memory entry named {} in this project", repr(&json!(name)))),
        Err(e) => error("project_memory_delete", e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_skill_change_tells_the_open_windows() {
        let base = std::env::temp_dir().join(format!("ducky-skills-changed-{}", crate::api::uuid4()));
        let api = crate::api::Api::new(std::sync::Arc::new(crate::store::http::Repos::new(base)), HashMap::new());
        changed_on(&api);
        let page = api.push.poll(0, std::time::Duration::ZERO).await;
        assert!(page.events.iter().any(|event| event["type"] == "skills_changed"), "{:?}", page.events);
    }

    #[test]
    fn named_projects_and_chat_scopes_run_here() {
        assert!(runs_here("project_memory_get", &json!({"project": "Some Island Name"})));
        assert!(runs_here("ducky_skills_set_pack", &json!({"scope": "chat", "chat_id": "c1"})));
    }

    #[test]
    fn append_reads_text_or_content() {
        let both = |k: &str| appended_text(&json!({"name": "n", k: "moved to vault 2"}));
        assert_eq!(both("text"), Ok("moved to vault 2".to_string()));
        assert_eq!(both("content"), both("text"));
        assert_eq!(appended_text(&json!({"text": "t", "content": "c"})), Ok("t".to_string()));
        assert_eq!(appended_text(&json!({"text": "", "content": "c"})), Ok("c".to_string()));
        let missing = appended_text(&json!({"name": "n"})).unwrap_err();
        assert!(missing.starts_with("project_memory_append(name, text, author): text is missing"), "{missing}");
    }

    #[test]
    fn user_owned_packs() {
        let man = |v: Value| v.as_object().cloned().unwrap();
        assert!(pack_is_user_owned(&man(json!({"kind": "custom"}))));
        assert!(pack_is_user_owned(&man(json!({}))));
        assert!(!pack_is_user_owned(&man(json!({"kind": "bundled", "origin": "user"}))));
        assert!(!pack_is_user_owned(&man(json!({"kind": "custom", "source": "Store"}))));
        assert!(pack_is_user_owned(&man(json!({"kind": "other", "origin": "user"}))));
        assert!(!pack_is_user_owned(&man(json!({"kind": "other"}))));
    }

    #[test]
    fn lean_hits_keep_only_what_an_agent_reads() {
        let row = json!({"tool": "", "where": "verse/core", "snippet": "s", "read": "skill_read_subskill(\"verse\")", "score": 0.9});
        assert_eq!(lean(&row), json!({"where": "verse/core", "snippet": "s", "read": "skill_read_subskill(\"verse\")"}));
        assert_eq!(title_words("my sub skill"), "My Sub Skill");
    }
}
