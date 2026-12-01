//! `panel_chats/conversations.py`: one chat's own setup (create it, its ducky config,
//! skills, style and files), the first-run welcome ducky, the ducky catalog and custom
//! Verse templates.

use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use base64::Engine;
use serde_json::{json, Map, Value};

use crate::agent::providers::models::{self, Catalog};
use crate::api::chats::normalize_ducky_style;
use crate::api::Api;
use crate::skills::selection;
use crate::store::chat_messages::Save;
use crate::store::pyjson::{float, pystr, truthy};
use crate::store::settings::Fields;

fn store_err(e: crate::store::Error) -> String {
    e.0
}

/// `str(value or "")`.
fn text(value: Option<&Value>) -> String {
    value.filter(|v| truthy(v)).map(pystr).unwrap_or_default()
}

/// The chat and its project, None when there is no such chat (`load_conversation`).
pub(super) async fn load(api: &Api, conv_id: &str, with_messages: bool) -> Result<Option<(String, Map<String, Value>)>, String> {
    let (who, chats) = (api.repos.who().await.map_err(store_err)?, api.repos.chats().await.map_err(store_err)?);
    let Some(project_id) = chats.conv_project_id(who.id.clone(), conv_id.to_string()).await.map_err(store_err)? else { return Ok(None) };
    let doc = chats.conv_get(who, conv_id.to_string(), Some(project_id.clone()), with_messages).await.map_err(store_err)?;
    Ok(doc.and_then(|d| d.as_object().cloned()).map(|d| (project_id, d)))
}

/// `save_conversation`: the chat's fields, and with `messages` its whole transcript.
pub(super) async fn save(api: &Api, project_id: &str, mut doc: Map<String, Value>, messages: Option<Vec<Value>>) -> Result<(), String> {
    let (who, chats) = (api.repos.who().await.map_err(store_err)?, api.repos.chats().await.map_err(store_err)?);
    doc.remove("messages");
    let save = Save { project_id: project_id.to_string(), doc, messages, dirty_from: None, expect_rev: None, base_hashes: None, dirty_rows: Vec::new() };
    chats.conv_save(who, save).await.map(|_| ()).map_err(store_err)
}

/// `notify_chats_changed(..., open_tab=False)`.
pub(super) fn chats_changed(api: &Api, doc: &Map<String, Value>) {
    notify(api, doc, false);
}

fn notify(api: &Api, doc: &Map<String, Value>, open: bool) {
    let field = |k: &str| doc.get(k).cloned().unwrap_or(Value::Null);
    api.publish(vec![json!({"type": "chats_changed", "conv_id": field("id"), "title": field("title"), "folder_id": field("folder_id"), "open": open})]);
}

/// The settings, as stored.
pub(super) async fn settings(api: &Api) -> Result<Fields, String> {
    api.repos.settings().await.map_err(store_err)?.load_fields().await.map_err(store_err)
}

/// The parity probe's catalog: set, it stands in for the plugin hosts' `model_catalog`.
static FAKE_CATALOG: Mutex<Option<Value>> = Mutex::new(None);

/// The parity probe: `{catalog}` answers `model_catalog` (null clears it).
pub fn set_fake_catalog(catalog: &Value) {
    *FAKE_CATALOG.lock().unwrap_or_else(|e| e.into_inner()) = (!catalog.is_null()).then(|| catalog.clone());
}

/// What the plugin hosts know of the coding agents and gateways (as a team seat reads it).
pub(super) async fn model_catalog() -> Catalog {
    if let Some(fake) = FAKE_CATALOG.lock().unwrap_or_else(|e| e.into_inner()).clone() {
        return serde_json::from_value(fake).unwrap_or_default();
    }
    let Some(pool) = crate::plugins::pool() else { return Catalog::default() };
    let answers = pool.broadcast("model_catalog", json!({}), Duration::from_secs(5)).await;
    answers.into_iter().flatten().find_map(|answer| serde_json::from_value(answer.get("catalog")?.clone()).ok()).unwrap_or_default()
}

fn thinking_effort(value: &str) -> String {
    let v = value.trim().to_lowercase();
    if matches!(v.as_str(), "" | "off" | "none" | "0") { "off".into() } else { v }
}

/// The installed skill packs (seeded first, as Python's skills calls do).
async fn installed_packs(api: &Api) -> Result<(Vec<String>, Vec<Value>, String), String> {
    let version = crate::api::site::app_version().to_string();
    crate::skills::on_pass(api, move |pass| {
        let _ = crate::skills::seeding::seed_skill_packs(pass, false, &version);
        (pass.list_pack_ids(), crate::skills::catalog::list_skill_packs(pass, false), crate::skills::revision::skills_revision(pass))
    })
    .await
}

/// `merge_selection` of the given lists, the installed packs, the skills revision and the
/// skill index a chat with that selection reads (`conversation_skill_text`).
async fn snapshot(api: &Api, enabled_packs: Option<&Value>, subs: Option<&Value>, disabled: Option<&Value>) -> Result<(selection::Selection, Vec<String>, String, String), String> {
    let version = crate::api::site::app_version().to_string();
    let (enabled_packs, subs, disabled) = (enabled_packs.cloned(), subs.cloned(), disabled.cloned());
    crate::skills::on_pass(api, move |pass| {
        let _ = crate::skills::seeding::seed_skill_packs(pass, false, &version);
        let installed = pass.list_pack_ids();
        let sel = selection::merge(enabled_packs.as_ref(), subs.as_ref(), disabled.as_ref(), &installed);
        let text = crate::skills::skill_index::conversation_skill_text(pass, Some(&json!(sel.disabled_packs)), Some(&json!(sel.enabled_subskills)), "");
        (sel, installed, crate::skills::revision::skills_revision(pass), text)
    })
    .await
}

/// `_apply_disabled_tool_ids_to_conv`: the chat's tool groups, the ones on now minus `ids`.
/// ponytail: no desktop-plugin tool rows here (they live in the plugin sidecar), so
/// `uefn_plugins` stays null and follows the Store.
async fn deny_tools(doc: &mut Map<String, Value>, ids: &Value) {
    let ids: Vec<String> = ids.as_array().into_iter().flatten().map(pystr).collect();
    crate::tools::groups::deny_tool_groups(doc, &crate::tools::groups::available(&[]).await, &ids);
}

/// `_conversation_row`.
fn conversation_row(doc: &Map<String, Value>) -> Value {
    let f = |k: &str| text(doc.get(k));
    let agent = f("coding_agent");
    json!({
        "id": f("id"), "title": f("title"), "ducky_style": f("ducky_style"), "ducky_name": f("ducky_name"), "profile_id": f("profile_id"),
        "ducky_personality": f("ducky_personality"), "tts_voice": f("tts_voice"),
        "tts_speed": doc.get("tts_speed").filter(|v| truthy(v)).and_then(float).unwrap_or(0.0),
        "thinking_effort": f("thinking_effort"), "file_path": f("file_path"), "model": f("model"), "provider": f("provider"),
        "coding_agent": if agent.is_empty() { "ducky".to_string() } else { agent },
    })
}

/// The person's New chat: a ducky on the Default Model (or the profile's model), last in
/// its folder, its tab opened.
pub(super) async fn create_conversation(api: Arc<Api>, args: Map<String, Value>) -> Result<Value, String> {
    let cfg = args.get("config").and_then(Value::as_object).cloned().unwrap_or_default();
    let doc = new_conversation(&api, &text(args.get("folder_id")), args.get("ducky_style"), &text(args.get("file_path")), &cfg).await?;
    notify(&api, &doc, true); // the person's own New chat
    Ok(conversation_row(&doc))
}

/// Finish the first-run setup and make the welcome ducky, whose first message offers the
/// walkthroughs. Once per app data; every later call is `created: false`.
pub(super) async fn finish_first_run_setup(api: Arc<Api>, _args: Map<String, Value>) -> Result<Value, String> {
    use crate::app_services::starter;
    let made = async {
        if !starter::finish_setup(&api).await? {
            return Ok(None);
        }
        let cfg = Map::from_iter([("title".to_string(), json!(starter::WELCOME_DUCKY_TITLE))]);
        let doc = new_conversation(&api, "", None, "", &cfg).await?;
        let message = json!({"role": "assistant", "content": starter::WELCOME_DUCKY_TEXT, "tours": starter::WELCOME_DUCKY_TOURS, "ts": crate::store::now()});
        let (who, chats) = (api.repos.who().await.map_err(store_err)?, api.repos.chats().await.map_err(store_err)?);
        chats.upsert_run_message(who, text(doc.get("id")), String::new(), message, crate::store::now(), None).await.map_err(store_err)?;
        starter::start_first_run_tour(&api, &text(doc.get("id"))).await?;
        Ok::<_, String>(Some(doc))
    };
    match made.await {
        Ok(None) => Ok(json!({"ok": true, "created": false})),
        Ok(Some(doc)) => {
            // Told only now, so the tab never opens on an empty chat.
            notify(&api, &doc, true);
            let mut out = json!({"ok": true, "created": true});
            out.as_object_mut().into_iter().for_each(|o| o.extend(conversation_row(&doc).as_object().cloned().unwrap_or_default()));
            Ok(out)
        }
        Err(error) => Ok(json!({"ok": false, "created": false, "error": error})),
    }
}

/// `_new_conversation`: the chat made and saved, not yet told to the windows.
async fn new_conversation(api: &Api, folder_id: &str, ducky_style: Option<&Value>, file_path: &str, cfg: &Map<String, Value>) -> Result<Fields, String> {
    let c = |k: &str| text(cfg.get(k)).trim().to_string();
    let mut style = match ducky_style {
        Some(Value::Null) | None => String::new(),
        Some(v) => pystr(v),
    };
    if cfg.get("ducky_style").and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty()) {
        style = c("ducky_style");
    }
    let fields = settings(api).await?;
    let default_model = text(fields.get("default_model")).trim().to_string();
    let catalog = model_catalog().await;
    let explicit = c("coding_agent");
    let mut agent: String;
    let (mut model, mut provider) = (String::new(), String::new());
    if cfg.contains_key("favorite_models") {
        let picked = models::allow_create_without_model(models::resolve_model_strict(&catalog, &cfg["favorite_models"], &default_model)).map_err(|r| r.message)?;
        (agent, model, provider) = (picked.coding_agent, picked.model, picked.provider);
        let forced = super::send::resolve_agent(&explicit).await;
        if !explicit.is_empty() && forced != "ducky" {
            if forced != agent && model.is_empty() {
                return Err(format!("Cannot force coding agent '{forced}' without an exact model selection."));
            }
            agent = forced;
        }
    } else {
        agent = super::send::resolve_agent(if explicit.is_empty() { "ducky" } else { &explicit }).await;
        // A branded chat (coding_agent "ducky") never takes a coding-agent Default Model.
        let force_ducky = !explicit.is_empty() && agent == "ducky";
        if agent == "ducky" {
            if let Ok(found) = models::resolve_model_strict(&catalog, &Value::Null, &default_model) {
                if force_ducky && found.coding_agent != "ducky" {
                    // ponytail: `_first_available_api_model` is the keep-agent fallback here.
                    if let (Some(pick), _) = models::chat_model_choice(&catalog, "", true) {
                        (model, provider) = (pick.model, pick.provider);
                    }
                } else {
                    (agent, model, provider) = (found.coding_agent, found.model, found.provider);
                }
            }
        }
    }
    // A chat made for another project (`project_slug`): an unknown one is refused. Every
    // chat is in the one list, so the project is only checked, nothing moves.
    crate::api::chats::project_root_for_create(api, &c("project_slug")).await?;
    let (sel, _, revision, skills) = snapshot(api, None, cfg.get("enabled_subskills").filter(|v| v.is_object()), cfg.get("disabled_packs").filter(|v| v.is_array())).await?;
    let data_dir = api.repos.data_dir().to_path_buf();
    let mut new = Fields::from_iter([
        ("folder_id".to_string(), json!(folder_id)),
        ("title".into(), json!(c("title"))),
        ("skill_snapshot".into(), json!(skills)),
        ("skill_snapshot_rev".into(), json!(revision)),
        ("disabled_packs".into(), json!(sel.disabled_packs)),
        ("enabled_subskills".into(), if sel.enabled_subskills.is_empty() { Value::Null } else { json!(sel.enabled_subskills) }),
        ("ducky_style".into(), json!(normalize_ducky_style(&data_dir, &style).await)),
        ("ducky_name".into(), json!(c("ducky_name"))),
        ("profile_id".into(), json!(c("profile_id"))),
        ("ducky_personality".into(), json!(text(cfg.get("ducky_personality")).trim())),
        ("tts_voice".into(), json!(c("tts_voice"))),
        ("tts_speed".into(), json!(cfg.get("tts_speed").filter(|v| truthy(v)).and_then(float).unwrap_or(0.0))),
        ("thinking_effort".into(), json!(thinking_effort(&c("thinking_effort")))),
        ("file_path".into(), json!(file_path.trim().replace('\\', "/"))),
        ("model".into(), json!(model)),
        ("provider".into(), json!(provider)),
        ("coding_agent".into(), json!(agent)),
    ]);
    deny_tools(&mut new, cfg.get("disabled_tool_ids").filter(|v| v.is_array()).unwrap_or(&json!([]))).await;
    crate::api::chats::for_teams::create_conversation(api, &new).await
}

/// `set_conversation_skill_selection`: the deny-list and sub-skill allowlists, saved
/// without touching `updated`.
async fn save_selection(api: &Api, conv_id: &str, disabled: Option<&Value>, enabled_packs: Option<&Value>, subs: Option<&Value>) -> Result<(Vec<String>, Value), String> {
    let (sel, installed, revision, skills) = snapshot(api, enabled_packs, subs, disabled).await?;
    let Some((project_id, mut doc)) = load(api, conv_id, false).await? else { return Ok((Vec::new(), json!({}))) };
    let subs = json!(sel.enabled_subskills);
    doc.extend([
        ("disabled_packs".to_string(), json!(sel.disabled_packs)),
        ("enabled_packs".into(), Value::Null),
        ("enabled_subskills".into(), if sel.enabled_subskills.is_empty() { Value::Null } else { subs.clone() }),
        ("enabled_skills".into(), Value::Null),
        ("skill_snapshot".into(), json!(skills)),
        ("skill_snapshot_rev".into(), json!(revision)),
    ]);
    save(api, &project_id, doc, None).await?;
    Ok((sel.enabled_packs(&installed), subs))
}

pub(super) async fn apply_ducky_config(api: Arc<Api>, args: Map<String, Value>) -> Result<Value, String> {
    let Some(cfg) = args.get("config").and_then(Value::as_object).cloned() else { return Ok(json!({"ok": false, "error": "config must be an object"})) };
    let cid = text(args.get("conv_id"));
    let Some((project_id, mut doc)) = load(&api, &cid, false).await? else { return Err(format!("Conversation not found: {cid}")) };
    let data_dir = api.repos.data_dir().to_path_buf();
    let given = |k: &str| cfg.get(k).filter(|v| !v.is_null());
    let str_of = |k: &str| given(k).map(pystr).map(|s| s.trim().to_string());
    doc.insert("ducky_style".into(), json!(normalize_ducky_style(&data_dir, &text(cfg.get("ducky_style"))).await));
    for name in ["ducky_name", "profile_id"] {
        if let Some(value) = str_of(name) {
            doc.insert(name.into(), json!(value));
        }
    }
    doc.insert("ducky_personality".into(), json!(text(cfg.get("ducky_personality")).trim()));
    if cfg.contains_key("tts_voice") {
        doc.insert("tts_voice".into(), json!(text(cfg.get("tts_voice")).trim()));
    }
    if cfg.contains_key("tts_speed") {
        doc.insert("tts_speed".into(), json!(cfg.get("tts_speed").filter(|v| truthy(v)).and_then(float).unwrap_or(0.0)));
    }
    if cfg.contains_key("thinking_effort") {
        doc.insert("thinking_effort".into(), json!(thinking_effort(&pystr(&cfg["thinking_effort"]))));
    }
    if let Some(title) = str_of("title").filter(|t| !t.is_empty()) {
        doc.insert("title".into(), json!(title.chars().take(120).collect::<String>()));
    }
    let disabled = given("disabled_packs").filter(|v| v.is_array()).cloned();
    let subs = given("enabled_subskills").filter(|v| v.is_object()).cloned();
    if disabled.is_some() || subs.is_some() {
        // Either list not given keeps the chat's own.
        let disabled = disabled.unwrap_or_else(|| doc.get("disabled_packs").filter(|v| v.is_array()).cloned().unwrap_or(json!([])));
        let subs = subs.unwrap_or_else(|| doc.get("enabled_subskills").filter(|v| v.is_object()).cloned().unwrap_or(json!({})));
        save(&api, &project_id, doc, None).await?;
        save_selection(&api, &cid, Some(&disabled), None, Some(&subs)).await?;
        let Some((_, again)) = load(&api, &cid, false).await? else { return Ok(json!({"ok": true})) };
        doc = again;
    }
    if let Some(ids) = given("disabled_tool_ids") {
        deny_tools(&mut doc, ids).await;
    }
    doc.insert("settings_edited".into(), json!(crate::store::now()));
    save(&api, &project_id, doc, None).await?;
    Ok(json!({"ok": true}))
}

pub(super) async fn get_conversation_skills(api: Arc<Api>, args: Map<String, Value>) -> Result<Value, String> {
    let (installed, packs, _) = installed_packs(&api).await?;
    let fields = settings(&api).await?;
    let sel = match load(&api, &text(args.get("conv_id")), false).await? {
        Some((_, doc)) => selection::for_conversation(&doc, &fields, &installed),
        None => selection::for_conversation(&Map::new(), &fields, &installed),
    };
    // For the UI: a pack with no stored allowlist shows every toggleable root as on.
    let mut subs = json!(sel.enabled_subskills);
    for pack in &packs {
        let pid = text(pack.get("id"));
        if pid.is_empty() || subs.get(&pid).is_some() || sel.disabled_packs.contains(&pid) {
            continue;
        }
        let toggleable: Vec<String> = pack["subskills"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|s| s.is_object() && !text(s.get("id")).trim().is_empty() && !s.get("parent_id").is_some_and(truthy) && !s.get("always_on").is_some_and(truthy))
            .map(|s| pystr(&s["id"]))
            .collect();
        subs[pid] = json!(toggleable);
    }
    let enabled = sel.enabled_packs(&installed);
    Ok(json!({"disabled_packs": sel.disabled_packs, "enabled_packs": enabled, "enabled_subskills": subs, "enabled_skills": enabled,
              "packs": packs, "catalog": packs, "primary_filename": "uefn"}))
}

/// Legacy: an allowlist of packs; every pack comes back on.
pub(super) async fn set_conversation_skills(api: Arc<Api>, args: Map<String, Value>) -> Result<Value, String> {
    let cid = text(args.get("conv_id"));
    let subs = load(&api, &cid, false).await?.and_then(|(_, d)| d.get("enabled_subskills").filter(|v| v.is_object()).cloned()).unwrap_or(json!({}));
    save_selection(&api, &cid, Some(&json!([])), None, Some(&subs)).await?;
    Ok(json!({"ok": true, "enabled_skills": [], "enabled_packs": []}))
}

pub(super) async fn set_conversation_skill_selection(api: Arc<Api>, args: Map<String, Value>) -> Result<Value, String> {
    let subs = args.get("enabled_subskills").cloned().unwrap_or(json!({}));
    let (packs, subs) = save_selection(&api, &text(args.get("conv_id")), None, args.get("enabled_packs"), Some(&subs)).await?;
    Ok(json!({"ok": true, "enabled_packs": packs, "enabled_subskills": subs, "enabled_skills": packs}))
}

/// Legacy: clears the default deny-list (all packs available).
pub(super) async fn set_default_skill_selection(api: Arc<Api>, _args: Map<String, Value>) -> Result<Value, String> {
    let (installed, _, _) = installed_packs(&api).await?;
    let cleared = Fields::from_iter([
        ("default_disabled_packs".to_string(), json!([])),
        ("default_enabled_packs".into(), json!([])),
        ("default_enabled_subskills".into(), json!({})),
        ("default_enabled_skills".into(), json!([])),
    ]);
    api.repos.settings().await.map_err(store_err)?.save_fields(cleared.clone(), cleared, None).await.map_err(store_err)?;
    let sel = selection::merge(None, None, Some(&json!([])), &installed).enabled_packs(&installed);
    Ok(json!({"ok": true, "default_disabled_packs": [], "default_enabled_packs": sel, "default_enabled_subskills": {}, "default_enabled_skills": sel}))
}

pub(super) async fn set_default_enabled_skills(api: Arc<Api>, args: Map<String, Value>) -> Result<Value, String> {
    set_default_skill_selection(api, args).await
}

pub(super) async fn set_conversation_ducky_style(api: Arc<Api>, args: Map<String, Value>) -> Result<Value, String> {
    let Some((project_id, mut doc)) = load(&api, &text(args.get("conv_id")), false).await? else { return Ok(Value::Null) };
    let data_dir = api.repos.data_dir().to_path_buf();
    doc.insert("ducky_style".into(), json!(normalize_ducky_style(&data_dir, &text(args.get("ducky_style"))).await));
    if let Some(personality) = args.get("ducky_personality").filter(|v| !v.is_null()) {
        doc.insert("ducky_personality".into(), json!(text(Some(personality)).trim()));
    }
    save(&api, &project_id, doc, None).await?;
    Ok(Value::Null)
}

/// `set_conversation_thinking_effort(conv_id, effort="off")`.
pub(super) async fn set_conversation_thinking_effort(api: Arc<Api>, args: Map<String, Value>) -> Result<Value, String> {
    let Some((project_id, mut doc)) = load(&api, &text(args.get("conv_id")), false).await? else {
        return Ok(json!({"ok": false, "error": "conversation not found"}));
    };
    let effort = args.get("effort").map_or_else(|| "off".to_string(), |v| text(Some(v)));
    let effort = thinking_effort(&effort);
    doc.insert("thinking_effort".into(), json!(effort));
    save(&api, &project_id, doc, None).await?;
    Ok(json!({"ok": true, "thinking_effort": effort}))
}

/// A file attached to an answer on an agent's question card, saved in that chat.
pub(super) async fn save_chat_file(api: Arc<Api>, args: Map<String, Value>) -> Result<Value, String> {
    let s = |k: &str| args.get(k).filter(|v| truthy(v)).map(pystr).unwrap_or_default();
    let data = s("data_base64");
    let encoded = data.split_once(',').map_or(data.as_str(), |(_, rest)| rest);
    let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(encoded.trim()) else {
        return Ok(json!({"ok": false, "error": "The file could not be read."}));
    };
    let fields = settings(&api).await?;
    let policy = match crate::files::ignore::IgnorePolicy::from_settings(&fields, Vec::new()) {
        Ok(policy) => policy,
        Err(error) => return Ok(json!({"ok": false, "error": error})),
    };
    let name = if s("name").is_empty() { "file".to_string() } else { s("name") };
    Ok(crate::files::media::save_chat_file(&s("conv_id"), &name, &raw, &policy))
}

// --------------------------------------------------------------------------- duckies

const CUSTOM_PREFIX: &str = "custom:";
const PNG_MAGIC: &[u8] = b"\x89PNG\r\n\x1a\n";

/// `bundled_duckies.json`: `(id, label, file)` per shipped ducky, and the default style.
static BUNDLED: LazyLock<(Vec<(String, String, String)>, String)> = LazyLock::new(|| {
    let file: Value = serde_json::from_str(include_str!("../../../../../ducky_app/frontend/bundled_duckies.json")).unwrap_or_default();
    let field = |item: &Value, name: &str| text(item.get(name)).trim().to_string();
    let rows: Vec<(String, String, String)> = file["duckies"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| item.is_object())
        .map(|item| (field(item, "id"), field(item, "label"), field(item, "file")))
        .filter(|(id, _, file)| !id.is_empty() && !file.is_empty())
        .map(|(id, label, file)| (id.clone(), if label.is_empty() { label_from_slug(&id) } else { label }, file))
        .collect();
    let default = field(&file, "default_style");
    let default = if default.is_empty() { rows.first().map(|r| r.0.clone()).unwrap_or_else(|| "classic".into()) } else { default };
    (rows, default)
});

/// `_label_from_slug`: "my-cool_duck" -> "My Cool Duck".
fn label_from_slug(slug: &str) -> String {
    let upper = |p: &str| {
        let mut chars = p.chars();
        chars.next().map(|first| first.to_uppercase().collect::<String>() + chars.as_str()).unwrap_or_default()
    };
    let parts: Vec<String> = slug.split(['-', '_']).filter(|p| !p.is_empty()).map(upper).collect();
    if parts.is_empty() { "Ducky".into() } else { parts.join(" ") }
}

/// `_SLUG_RE`: `^[a-z0-9][a-z0-9_-]{0,63}$`.
fn valid_slug(slug: &str) -> bool {
    let first = slug.chars().next().is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    first && slug.len() <= 64 && slug.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

/// `Path(name).stem.lower()`.
fn stem(name: &str) -> String {
    let stem = match name.rfind('.') {
        Some(dot) if dot > 0 => &name[..dot],
        _ => name,
    };
    stem.to_lowercase()
}

fn custom_dir(api: &Api) -> PathBuf {
    api.repos.data_dir().join("duckies")
}

/// `panel_ui_http_url`: the page's address, one port below the listener's.
#[allow(clippy::disallowed_methods)] // one small file, read on a catalog call
fn panel_url() -> String {
    let pinned = std::env::var("UEFN_DUCKY_PANEL_PORT").ok().and_then(|p| p.trim().parse::<i64>().ok()).filter(|p| *p != 0);
    let saved = || {
        let file: Value = std::fs::read(crate::app_data_dir().join("panel_port.json")).ok().and_then(|b| serde_json::from_slice(&b).ok())?;
        file["port"].as_i64().filter(|p| (1026..65535).contains(p))
    };
    format!("http://127.0.0.1:{}/", pinned.or_else(saved).unwrap_or(4200) - 1)
}

fn custom_row(slug: &str, file: &str, base: &str) -> Value {
    json!({"id": format!("{CUSTOM_PREFIX}{slug}"), "label": label_from_slug(slug), "file": file, "kind": "custom", "url": format!("{base}duckies/custom/{slug}.png")})
}

pub(super) async fn list_ducky_catalog(api: Arc<Api>, _args: Map<String, Value>) -> Result<Value, String> {
    let base = panel_url();
    let builtin: Vec<Value> = BUNDLED.0.iter().map(|(id, label, file)| json!({"id": id, "label": label, "file": file, "kind": "builtin", "url": format!("./duckies/{file}")})).collect();
    let folder = custom_dir(&api);
    #[allow(clippy::disallowed_methods)] // runs in spawn_blocking
    let scan = move || {
        let mut files: Vec<String> = std::fs::read_dir(folder)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.path().is_file())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|name| name.to_lowercase().ends_with(".png"))
            .collect();
        files.sort_by_key(|name| stem(name));
        files
    };
    let files = tokio::task::spawn_blocking(scan).await.unwrap_or_default();
    let custom: Vec<Value> = files.iter().map(|name| custom_row(&stem(name), name, &base)).collect();
    Ok(json!({"builtin": builtin, "custom": custom, "default_style": BUNDLED.1, "custom_base_url": base}))
}

/// `save_custom_ducky_png`: a PNG under the data folder's `duckies/`, named by its slug.
pub(super) async fn upload_custom_ducky(api: Arc<Api>, args: Map<String, Value>) -> Result<Value, String> {
    let name = text(args.get("filename"));
    let name = name.trim().replace('\\', "/");
    let name = name.rsplit('/').next().unwrap_or_default();
    let slug = stem(name);
    if !valid_slug(&slug) {
        return Err("PNG name must be letters, numbers, _ or -".into());
    }
    if BUNDLED.0.iter().any(|(id, ..)| *id == slug) {
        return Err(format!("{slug} is a built-in ducky — pick another name"));
    }
    let raw = text(args.get("png_base64"));
    let raw = raw.trim();
    let raw = match raw.split_once(',') {
        Some((head, rest)) if head.to_lowercase().starts_with("data:") => rest,
        _ => raw,
    };
    let data = base64::engine::general_purpose::STANDARD.decode(raw).map_err(|_| "Invalid base64 image data".to_string())?;
    if !data.starts_with(PNG_MAGIC) {
        return Err("Only PNG images are supported".into());
    }
    let file = format!("{slug}.png");
    let folder = custom_dir(&api);
    let dest = folder.join(&file);
    tokio::fs::create_dir_all(&folder).await.map_err(|e| e.to_string())?;
    tokio::fs::write(&dest, data).await.map_err(|e| e.to_string())?;
    Ok(custom_row(&slug, &file, &panel_url()))
}

pub(super) async fn delete_custom_ducky(api: Arc<Api>, args: Map<String, Value>) -> Result<Value, String> {
    let raw = text(args.get("style_id"));
    let slug = raw.trim().strip_prefix(CUSTOM_PREFIX).map(|s| s.trim().to_lowercase()).filter(|s| valid_slug(s));
    let path = slug.map(|slug| custom_dir(&api).join(format!("{slug}.png")));
    let ok = match path {
        Some(path) if tokio::fs::metadata(&path).await.is_ok_and(|m| m.is_file()) => tokio::fs::remove_file(&path).await.is_ok(),
        _ => false,
    };
    Ok(json!({"ok": ok}))
}

// --------------------------------------------------------------------------- Verse templates

use crate::files::verse_templates;

pub(super) async fn list_custom_verse_templates(_api: Arc<Api>, _args: Map<String, Value>) -> Result<Value, String> {
    Ok(json!(verse_templates::list().iter().map(verse_templates::Entry::to_dict).collect::<Vec<_>>()))
}

pub(super) async fn get_custom_verse_template(_api: Arc<Api>, args: Map<String, Value>) -> Result<Value, String> {
    Ok(verse_templates::get(&text(args.get("template_id"))).map_or(Value::Null, |e| e.to_dict()))
}

/// The panel refuses a blank icon; the tool's `save` puts 📄 on an empty one, and a blank
/// one ("  ") is refused there in the same order.
pub(super) async fn save_custom_verse_template(_api: Arc<Api>, mut args: Map<String, Value>) -> Result<Value, String> {
    if text(args.get("icon")).is_empty() {
        args.insert("icon".into(), json!(" "));
    }
    verse_templates::save(&Value::Object(args)).map(|e| e.to_dict())
}

pub(super) async fn delete_custom_verse_template(_api: Arc<Api>, args: Map<String, Value>) -> Result<Value, String> {
    let answer = verse_templates::delete_answer(&text(args.get("template_id")), true);
    Ok(json!({"ok": answer["ok"] == true}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ducky_names() {
        assert_eq!(label_from_slug("my-cool_duck"), "My Cool Duck");
        assert_eq!(label_from_slug("--"), "Ducky");
        assert_eq!(stem("Cool.Duck.png"), "cool.duck");
        assert_eq!(stem(".png"), ".png");
        assert!(valid_slug("a_1-b") && !valid_slug("_a") && !valid_slug("A") && !valid_slug(&"a".repeat(65)));
        assert_eq!(thinking_effort(" None "), "off");
        assert_eq!(thinking_effort("High"), "high");
    }
}
