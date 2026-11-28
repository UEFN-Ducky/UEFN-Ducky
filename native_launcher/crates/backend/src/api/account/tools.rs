//! The person's own look and duckies, as agent tools: Settings → Appearance
//! (`backend/tools/panel/panel_appearance.py`) and Settings → Duckies
//! (`panel_profiles.py`, `ducky_panel.ducky_list_duckies`).
//!
//! Python's tools reach the window's panel methods over HTTP; here they are the same
//! methods called in this process (`api::settings`, the plugin hosts' contributions), so
//! every write still saves once and redraws every window.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use crate::agent::providers::models::{resolve_model_strict, Catalog};
use crate::api::chats::for_teams::{agent_profile, normalize_profile};
use crate::api::{settings, uuid4, Api};
use crate::plugins::panel_methods::{forward, Route};
use crate::store::duckies;
use crate::store::pyjson::{pystr, repr, truthy};
use crate::tools::core::{arg_bool, arg_str, text, tool_json};
use crate::tools::Run;

type Fields = Map<String, Value>;

const FOUNDATION_KEYS: [&str; 5] = ["accent", "bg", "surface", "text", "border"];
const STATUS_FIELDS: [&str; 4] = ["bg", "border", "text", "dim"];
// ponytail: the keys of DEFAULT_CSS_VARS in web/src/theme/defaultTokens.ts, a hint only.
const CORE_VARIABLES: [&str; 31] = [
    "bg", "sidebar", "card", "card-hover", "panel-header", "btn-bg", "btn-hover", "btn-pressed", "fg", "fg-dim", "muted", "border",
    "border-light", "border-focus", "select", "green", "red", "amber", "blue", "purple", "yellow", "accent", "accent-hover",
    "dropdown-bg", "radius", "radius-sm", "font-ui", "font-mono", "font-ui-size", "font-mono-size", "blur-md",
];
const APP_SOUND_HOOKS: [&str; 6] = ["tab.changed", "settings.opened", "agent.selected", "agent.done", "agent.error", "verse.errors"];
const PLUGIN_PROFILE_PREFIX: &str = "__plugin__:";
const ACTIVATE_WAIT: Duration = Duration::from_secs(6);
const BLOCKED: &str = "Appearance changes are off: the person turned off 'Change Ducky Settings' (Settings → Account).";
const USE_EXISTING: &str = "Not created: a team seats the existing ducky profiles. Pick one with ducky_list_duckies and \
    seat it with ducky_group_invite or ducky_spawn_chat(ducky=<name>); give it its job in the plan. \
    New profiles are the person's to make in Settings → Duckies.";
const PROFILE_FIELDS: [&str; 10] =
    ["name", "ducky_style", "ducky_personality", "when_to_use", "disabled_packs", "enabled_subskills", "disabled_tool_ids", "favorite_models", "tts_voice", "tts_speed"];
const PATCH_ALIASES: [(&str, &str); 12] = [
    ("display_name", "name"),
    ("name", "name"),
    ("style", "ducky_style"),
    ("ducky_style", "ducky_style"),
    ("personality", "ducky_personality"),
    ("ducky_personality", "ducky_personality"),
    ("when_to_use", "when_to_use"),
    ("disabled_packs", "disabled_packs"),
    ("enabled_subskills", "enabled_subskills"),
    ("disabled_tool_ids", "disabled_tool_ids"),
    ("favorite_model", "favorite_models"),
    ("favorite_models", "favorite_models"),
];

/// The built-in themes' ids and names (`appearance_builtin_profiles`), Default alone when
/// the file has none.
static BUILT_IN: LazyLock<Vec<(String, Value)>> = LazyLock::new(|| {
    let file: Value = serde_json::from_str(include_str!("../../../../../../ducky_app/frontend/appearance_builtin_profiles.json")).unwrap_or_default();
    let rows = file["profiles"].as_array().cloned().unwrap_or_default();
    let mut out: Vec<(String, Value)> = rows
        .iter()
        .filter_map(|row| {
            let id = s(&row["id"]).trim().to_string();
            (!id.is_empty()).then(|| (id.clone(), if truthy(&row["name"]) { row["name"].clone() } else { json!(id) }))
        })
        .collect();
    if out.is_empty() {
        out.push(("__default__".into(), json!("Default")));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
});

/// The shipped duckies' ids (`bundled_agent_profiles.json`).
static SHIPPED: LazyLock<Vec<String>> = LazyLock::new(|| {
    let file: Value = serde_json::from_str(include_str!("../../../../../../ducky_app/frontend/bundled_agent_profiles.json")).unwrap_or_default();
    let rows = file["profiles"].as_array().cloned().unwrap_or_default();
    rows.iter().map(|row| s(&row["id"]).trim().to_string()).filter(|id| !id.is_empty()).collect()
});

/// The ducky pictures a profile may use (`ducky_assets.list_bundled_duckies`).
/// ponytail: only `bundled_duckies.json`; Python scans the web build when it is missing.
static STYLES: LazyLock<Vec<String>> = LazyLock::new(|| {
    let file: Value = serde_json::from_str(include_str!("../../../../../../ducky_app/frontend/bundled_duckies.json")).unwrap_or_default();
    let rows = file["duckies"].as_array().cloned().unwrap_or_default();
    rows.iter()
        .filter(|row| row.is_object() && !field(row, "file").is_empty())
        .map(|row| field(row, "id"))
        .filter(|id| !id.is_empty())
        .collect()
});

/// The agent tools here, in `tools::table()`'s shape.
pub fn tools() -> HashMap<&'static str, Run> {
    macro_rules! table {
        ($($name:ident,)*) => {
            HashMap::from([$((stringify!($name), (|args, who| Box::pin($name(args, who))) as Run),)*])
        };
    }
    table! {
        ducky_appearance_get,
        ducky_appearance_set,
        ducky_appearance_profile,
        ducky_list_duckies,
        ducky_profile_list,
        ducky_profile_get,
        ducky_profile_set,
        ducky_profile_create,
        ducky_profile_duplicate,
    }
}

/// `str(value or "")`.
fn s(value: &Value) -> String {
    if truthy(value) {
        pystr(value)
    } else {
        String::new()
    }
}

/// `str(item.get(name, "")).strip()`: a missing field is "", a null one "None".
fn field(item: &Value, name: &str) -> String {
    item.get(name).map(|value| pystr(value).trim().to_string()).unwrap_or_default()
}

/// A Python list of strings as it prints: `['a', 'b']`.
fn py_list<'a>(items: impl IntoIterator<Item = &'a str>) -> String {
    format!("[{}]", items.into_iter().map(|item| repr(&json!(item))).collect::<Vec<_>>().join(", "))
}

fn answer(value: Value, args: &Value) -> Value {
    text(tool_json(&value, arg_bool(args, "pretty")))
}

fn app() -> Result<&'static Arc<Api>, String> {
    crate::bridge::island_host::app().ok_or_else(|| "The Ducky window isn't answering: the app has not started".to_string())
}

fn object(value: &Value) -> Fields {
    value.as_object().cloned().unwrap_or_default()
}

// --------------------------------------------------------------------------- appearance

async fn current(api: &Arc<Api>) -> Result<Value, String> {
    settings::get_appearance(Arc::clone(api), Fields::new()).await
}

/// `get_uefn_plugin_contributions` of every plugin host; nothing when none answers.
async fn contributions(api: &Arc<Api>) -> Value {
    forward(Arc::clone(api), "get_uefn_plugin_contributions", Route::Every, Fields::new()).await.unwrap_or_else(|_| json!({}))
}

async fn writes_blocked(api: &Arc<Api>) -> Option<&'static str> {
    match settings::load(api).await {
        Ok(loaded) if truthy(loaded.get("allow_settings_write")) => None,
        // ponytail: settings that cannot be read count as off, as Python raises out of the tool.
        _ => Some(BLOCKED),
    }
}

fn enabled_rows<'a>(contrib: &'a Value, kind: &str) -> Vec<&'a Value> {
    let enabled: Vec<String> = contrib["enabled_ids"].as_array().into_iter().flatten().map(|id| pystr(id).trim().to_lowercase()).collect();
    let rows = contrib[kind].as_array().into_iter().flatten();
    rows.filter(|row| row.is_object() && enabled.contains(&s(&row["plugin_id"]).trim().to_lowercase())).collect()
}

/// `_ref`: `plugin:<plugin>:<id>`.
fn plugin_ref(plugin_id: &Value, local_id: &Value) -> String {
    format!("plugin:{}:{}", pystr(plugin_id).trim().to_lowercase(), pystr(local_id).trim())
}

/// `a or b` on two fields.
fn either(row: &Value, first: &str, then: &str) -> Value {
    if truthy(&row[first]) {
        row[first].clone()
    } else {
        row[then].clone()
    }
}

/// `build_catalog`: every theme, effect, skin and sound an agent can pick, and the keys it can set.
fn build_catalog(contrib: &Value, current: &Value) -> Value {
    let mut profiles: Vec<Value> = BUILT_IN.iter().map(|(id, name)| json!({"id": id, "name": name, "kind": "built_in"})).collect();
    for row in enabled_rows(contrib, "appearance_profiles") {
        profiles.push(json!({
            "id": format!("{PLUGIN_PROFILE_PREFIX}{}:{}", pystr(&row["plugin_id"]).trim().to_lowercase(), pystr(&row["id"])),
            "name": either(row, "name", "id"),
            "kind": "plugin",
            "plugin_id": row["plugin_id"],
        }));
    }
    for profile in current["profiles"].as_array().into_iter().flatten() {
        profiles.push(json!({"id": profile["id"], "name": profile["name"], "kind": "user"}));
    }
    let picks = |kind: &str| -> Vec<Value> {
        let rows = enabled_rows(contrib, kind).into_iter();
        rows.map(|row| json!({"id": plugin_ref(&row["plugin_id"], &row["id"]), "label": either(row, "label", "id"), "plugin_id": row["plugin_id"]})).collect()
    };
    let sounds: Vec<Value> = enabled_rows(contrib, "sounds").into_iter().map(|row| json!({"ref": plugin_ref(&row["plugin_id"], &row["id"]), "label": either(row, "label", "id")})).collect();
    let mut hooks: Vec<String> = APP_SOUND_HOOKS.iter().map(|hook| hook.to_string()).collect();
    hooks.extend(enabled_rows(contrib, "hooks").into_iter().filter(|row| truthy(&row["id"])).map(|row| pystr(&row["id"])));
    json!({
        "profiles": profiles,
        "effects": picks("appearance_effects"),
        "skins": picks("appearance_skins"),
        "sounds": sounds,
        "sound_hooks": hooks,
        "foundation_keys": FOUNDATION_KEYS,
        "core_variables": CORE_VARIABLES,
        "status_fields": STATUS_FIELDS,
        "sound_ref_forms": ["builtin:<name> (click, pop, ding, error-buzz, ...)", "plugin:<plugin>:<sound>", "file:<name>", "\"\" = silent"],
    })
}

/// `_merge_flat`: `""` or null removes a key; every value is kept as text.
fn merge_flat(base: &Value, patch: &Fields, allowed: Option<&[&str]>, label: &str) -> Result<Value, String> {
    let mut out: Fields = base.as_object().into_iter().flatten().filter(|(_, value)| truthy(value)).map(|(key, value)| (key.clone(), json!(pystr(value)))).collect();
    for (raw, value) in patch {
        let key = raw.trim();
        let key = key.strip_prefix("--").unwrap_or(key).to_string();
        if let Some(allowed) = allowed.filter(|allowed| !allowed.contains(&key.as_str())) {
            return Err(format!("{label}: '{key}' isn't one of {}", py_list(allowed.iter().copied())));
        }
        if value.is_null() || value == "" {
            out.shift_remove(&key);
        } else {
            out.insert(key, json!(pystr(value)));
        }
    }
    Ok(Value::Object(out))
}

/// Python's `float(value)` for a sound volume.
fn volume(value: &Value) -> Result<f64, String> {
    match value {
        Value::Bool(b) => Ok(f64::from(u8::from(*b))),
        Value::Number(n) => Ok(n.as_f64().unwrap_or(0.0)),
        Value::String(raw) => raw.trim().parse().map_err(|_| format!("could not convert string to float: {}", repr(value))),
        Value::Null => Err("float() argument must be a string or a real number, not 'NoneType'".into()),
        Value::Array(_) => Err("float() argument must be a string or a real number, not 'list'".into()),
        Value::Object(_) => Err("float() argument must be a string or a real number, not 'dict'".into()),
    }
}

/// What `ducky_appearance_set` was given (`None` for an argument left out or null).
struct Patch {
    foundation: Option<Fields>,
    overrides: Option<Fields>,
    status_overrides: Option<Fields>,
    effect_id: Option<String>,
    effects_enabled: Option<bool>,
    skin_id: Option<String>,
    sounds: Option<Fields>,
}

impl Patch {
    fn from(args: &Value) -> Patch {
        // `if foundation:`: an empty object changes nothing.
        let map = |name: &str| args[name].as_object().filter(|map| !map.is_empty()).cloned();
        let word = |name: &str| (!args[name].is_null()).then(|| pystr(&args[name]));
        Patch {
            foundation: map("foundation"),
            overrides: map("overrides"),
            status_overrides: map("status_overrides"),
            effect_id: word("effect_id"),
            effects_enabled: (!args["effects_enabled"].is_null()).then(|| arg_bool(args, "effects_enabled")),
            skin_id: word("skin_id"),
            sounds: map("sounds"),
        }
    }
}

fn ids(catalog: &Value, kind: &str) -> Vec<String> {
    catalog[kind].as_array().into_iter().flatten().map(|row| pystr(&row["id"])).collect()
}

/// `merge_appearance`: the whole look after the patch, or why it can't be.
fn merge_appearance(current: &Value, catalog: &Value, patch: &Patch) -> Result<Value, String> {
    let mut next = current.clone();
    if let Some(foundation) = &patch.foundation {
        next["foundation"] = merge_flat(&next["foundation"], foundation, Some(&FOUNDATION_KEYS[..]), "foundation")?;
    }
    if let Some(overrides) = &patch.overrides {
        next["overrides"] = merge_flat(&next["overrides"], overrides, None, "overrides")?;
    }
    if let Some(statuses) = &patch.status_overrides {
        let mut rows: Fields = object(&next["status_overrides"]).into_iter().filter(|(_, row)| row.is_object()).collect();
        for (status, fields) in statuses {
            let Some(fields) = fields.as_object() else {
                return Err(format!("status_overrides.{status} must be an object of {}", py_list(STATUS_FIELDS)));
            };
            let row = merge_flat(rows.get(status).unwrap_or(&Value::Null), fields, Some(&STATUS_FIELDS[..]), &format!("status_overrides.{status}"))?;
            if row.as_object().is_some_and(|row| !row.is_empty()) {
                rows.insert(status.clone(), row);
            } else {
                rows.shift_remove(status);
            }
        }
        next["status_overrides"] = Value::Object(rows);
    }
    let mut effects_enabled = patch.effects_enabled;
    if let Some(effect) = &patch.effect_id {
        let effect = effect.trim();
        let known = ids(catalog, "effects");
        if !effect.is_empty() && !known.iter().any(|id| id == effect) {
            return Err(format!("effect_id '{effect}' isn't an installed effect; pick one of {} or build one as a plugin", py_list(known.iter().map(String::as_str))));
        }
        next["effect_id"] = json!(effect);
        effects_enabled = effects_enabled.or(Some(!effect.is_empty()));
    }
    if let Some(on) = effects_enabled {
        next["effects_enabled"] = json!(on);
    }
    if let Some(skin) = &patch.skin_id {
        let skin = skin.trim();
        let known = ids(catalog, "skins");
        if !skin.is_empty() && !known.iter().any(|id| id == skin) {
            return Err(format!("skin_id '{skin}' isn't an installed skin; pick one of {} or build one as a plugin", py_list(known.iter().map(String::as_str))));
        }
        if !skin.is_empty() && !s(&next["active_profile_id"]).starts_with(PLUGIN_PROFILE_PREFIX) {
            // The window drops a skin on Default and the person's own themes.
            return Err("A skin only stays on with a plugin theme: switch to one first (ducky_appearance_profile action=activate)".into());
        }
        next["skin_id"] = json!(skin);
    }
    if let Some(sounds) = &patch.sounds {
        let mut now = object(&next["sounds"]);
        let mut mapping = object(now.get("mapping").unwrap_or(&Value::Null));
        for (hook, sound) in sounds.get("mapping").and_then(Value::as_object).into_iter().flatten() {
            mapping.insert(hook.clone(), json!(if sound.is_null() { String::new() } else { pystr(sound) }));
        }
        now.insert("mapping".into(), Value::Object(mapping));
        if let Some(on) = sounds.get("enabled") {
            now.insert("enabled".into(), json!(truthy(on)));
        }
        if let Some(level) = sounds.get("volume") {
            now.insert("volume".into(), json!(volume(level)?.clamp(0.0, 1.0)));
        }
        next["sounds"] = Value::Object(now);
    }
    let active = s(&next["active_profile_id"]);
    if active.starts_with(PLUGIN_PROFILE_PREFIX) {
        // The snapshot the window keeps per plugin theme, so switching away and back keeps it.
        let or_empty = |name: &str| if truthy(&next[name]) { next[name].clone() } else { json!({}) };
        let kept = json!({
            "foundation": or_empty("foundation"),
            "overrides": or_empty("overrides"),
            "status_overrides": or_empty("status_overrides"),
            "effect_id": s(&next["effect_id"]),
            "effects_enabled": truthy(&next["effects_enabled"]),
            "skin_id": s(&next["skin_id"]),
        });
        let mut patches = object(&next["profile_patches"]);
        patches.insert(active, kept);
        next["profile_patches"] = Value::Object(patches);
    }
    Ok(next)
}

/// `resolve_profile_id`: a theme by its id, its name or a plugin theme's own id.
fn resolve_profile_id(wanted: &str, profiles: &[Value]) -> Option<String> {
    let wanted = wanted.trim();
    if wanted.is_empty() {
        return None;
    }
    let low = wanted.to_lowercase();
    let tests: [&dyn Fn(&Value) -> bool; 3] = [
        &|p| p["id"] == wanted,
        &|p| s(&p["name"]).trim().to_lowercase() == low,
        &|p| s(&p["id"]).to_lowercase().ends_with(&format!(":{low}")),
    ];
    for test in tests {
        let hits: Vec<&Value> = profiles.iter().filter(|p| test(p)).collect();
        if let [one] = hits.as_slice() {
            return Some(pystr(&one["id"]));
        }
    }
    None
}

pub async fn ducky_appearance_get(args: Value, _who: Value) -> Value {
    let out = async {
        let api = app()?;
        let current = current(api).await?;
        let catalog = build_catalog(&contributions(api).await, &current);
        Ok::<_, String>(json!({"ok": true, "appearance": current, "catalog": catalog}))
    };
    answer(out.await.unwrap_or_else(|error| json!({"ok": false, "error": error})), &args)
}

pub async fn ducky_appearance_set(args: Value, _who: Value) -> Value {
    let out = async {
        let api = app()?;
        if let Some(blocked) = writes_blocked(api).await {
            return Ok(json!({"ok": false, "error": blocked}));
        }
        let patch = Patch::from(&args);
        let current = current(api).await?;
        let picks = patch.effect_id.as_deref().is_some_and(|id| !id.is_empty()) || patch.skin_id.as_deref().is_some_and(|id| !id.is_empty());
        let catalog = if picks { build_catalog(&contributions(api).await, &current) } else { json!({}) };
        let next = merge_appearance(&current, &catalog, &patch)?;
        if arg_bool(&args, "dry_run") {
            return Ok(json!({"ok": true, "dry_run": true, "before": current, "after": next}));
        }
        settings::save_appearance(Arc::clone(api), object(&json!({"patch": next}))).await?;
        let active = s(&next["active_profile_id"]);
        if current["profiles"].as_array().into_iter().flatten().any(|p| p["id"] == active.as_str()) {
            settings::update_active_appearance_profile(Arc::clone(api), Fields::new()).await?;
        }
        Ok::<_, String>(json!({"ok": true, "appearance": self::current(api).await?}))
    };
    answer(out.await.unwrap_or_else(|error| json!({"ok": false, "error": error})), &args)
}

/// Every window shows the look as saved now.
async fn push_live(api: &Arc<Api>) -> Result<(), String> {
    let look = current(api).await?;
    settings::push_appearance_live(Arc::clone(api), object(&json!({"data": look}))).await.map(drop)
}

pub async fn ducky_appearance_profile(args: Value, _who: Value) -> Value {
    let act = arg_str(&args, "action").trim().to_lowercase();
    let (wanted, name) = (arg_str(&args, "profile"), arg_str(&args, "name"));
    let out = async {
        let api = app()?;
        let current = current(api).await?;
        let profiles = build_catalog(&contributions(api).await, &current)["profiles"].as_array().cloned().unwrap_or_default();
        if act == "list" {
            return Ok(json!({"ok": true, "active": current["active_profile_id"], "profiles": profiles}));
        }
        if let Some(blocked) = writes_blocked(api).await {
            return Ok(json!({"ok": false, "error": blocked}));
        }
        if act == "save_as" {
            if name.trim().is_empty() {
                return Ok(json!({"ok": false, "error": "save_as needs a name"}));
            }
            let saved = settings::save_appearance_profile(Arc::clone(api), object(&json!({"name": name}))).await?;
            push_live(api).await?;
            return Ok(json!({"ok": true, "profile": saved}));
        }
        let Some(id) = resolve_profile_id(&wanted, &profiles) else {
            return Ok(json!({"ok": false, "error": format!("No single theme matches '{wanted}'"), "profiles": profiles}));
        };
        let out = match act.as_str() {
            "activate" => {
                // The main window loads it as if picked in Settings (AppearanceContext loadProfile).
                api.publish(vec![json!({"type": "appearance_profile_requested", "id": id, "at": crate::store::now()})]);
                let deadline = Instant::now() + ACTIVATE_WAIT;
                while Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    let now = self::current(api).await?;
                    if now["active_profile_id"] == id.as_str() {
                        return Ok(json!({"ok": true, "active": id, "appearance": now}));
                    }
                }
                return Ok(json!({"ok": false, "error": format!("The Ducky window didn't switch to {id} within {} s", ACTIVATE_WAIT.as_secs())}));
            }
            "rename" if name.trim().is_empty() => return Ok(json!({"ok": false, "error": "rename needs a name"})),
            "rename" => settings::rename_appearance_profile(Arc::clone(api), object(&json!({"profile_id": id, "name": name}))).await?,
            "delete" => settings::delete_appearance_profile(Arc::clone(api), object(&json!({"profile_id": id}))).await?,
            _ => return Ok(json!({"ok": false, "error": "action must be list, activate, save_as, rename or delete"})),
        };
        push_live(api).await?;
        Ok::<_, String>(json!({"ok": true, "result": out}))
    };
    answer(out.await.unwrap_or_else(|error| json!({"ok": false, "error": error})), &args)
}

// --------------------------------------------------------------------------- duckies

/// `_library`: (profile, archived) for every shipped ducky, then the custom ones in the
/// order made; deleted ones left out.
/// ponytail: one row read per ducky (`agent_profile`); one read for all if the list grows past ~100.
async fn library(api: &Api) -> Result<Vec<(Value, bool)>, String> {
    let store = api.repos.store().await.map_err(|e| e.to_string())?;
    let who = api.repos.who().await.map_err(|e| e.to_string())?;
    let rows = duckies::list_all(store, who, true).await.map_err(|e| e.to_string())?;
    let row_of = |id: &str| rows.iter().rfind(|row| row["id"] == id);
    let mut out = Vec::new();
    for id in SHIPPED.iter() {
        if row_of(id).is_some_and(|row| truthy(&row["deleted"])) {
            continue;
        }
        if let Some(profile) = agent_profile(api, id).await? {
            out.push((profile, row_of(id).is_some_and(|row| truthy(&row["archived"]))));
        }
    }
    for row in rows.iter().filter(|row| row["kind"] == "custom" && !truthy(&row["deleted"]) && !SHIPPED.contains(&pystr(&row["id"]))) {
        if let Some(profile) = agent_profile(api, &pystr(&row["id"])).await? {
            out.push((profile, truthy(&row["archived"])));
        }
    }
    Ok(out)
}

/// `list_agent_profiles_available`: every ducky, Archive included.
async fn available(api: &Api) -> Result<Vec<Value>, String> {
    Ok(library(api).await?.into_iter().map(|(profile, _)| profile).collect())
}

/// `_team_caller`: the calling chat sits in a group (a lead or a member).
async fn team_caller(api: &Api, who: &Value) -> bool {
    let chat = arg_str(who, "conv_id").trim().to_string();
    !chat.is_empty() && crate::agent::plans::team::chat_and_group_ids(api, &chat).await.len() > 1
}

fn notify_changed(api: &Api) {
    api.publish(vec![json!({"type": "duckies_changed"})]);
}

/// The model catalog the plugin hosts know (as a team seat reads it).
async fn catalog() -> Catalog {
    let Some(pool) = crate::plugins::pool() else { return Catalog::default() };
    let answers = pool.broadcast("model_catalog", json!({}), Duration::from_secs(5)).await;
    answers.into_iter().flatten().find_map(|answer| serde_json::from_value(answer.get("catalog")?.clone()).ok()).unwrap_or_default()
}

/// `_exact_model`: a bare model id is saved as the exact pick it resolves to.
/// ponytail: any text with a `:` is taken as a pick already (Python asks `parse_selection`).
fn exact_model(catalog: &Catalog, raw: &str) -> String {
    let wanted = raw.trim();
    if wanted.is_empty() || wanted.contains(':') {
        return wanted.to_string();
    }
    resolve_model_strict(catalog, &json!([wanted]), "").map_or_else(|_| wanted.to_string(), |pick| pick.selection)
}

/// `_normalize_patch`: the fields a caller may change, by their profile names.
async fn normalize_patch(patch: &Value) -> Fields {
    let mut out = Fields::new();
    for (key, value) in patch.as_object().into_iter().flatten() {
        let Some((_, name)) = PATCH_ALIASES.iter().find(|(alias, _)| alias == key) else { continue };
        let value = match (*name, value) {
            ("favorite_models", Value::Array(_)) => value.clone(),
            ("favorite_models", one) => json!(if truthy(one) { vec![pystr(one)] } else { Vec::new() }),
            _ => value.clone(),
        };
        out.insert(name.to_string(), value);
    }
    if out.get("favorite_models").is_some_and(truthy) {
        let catalog = catalog().await;
        let picks: Vec<String> = out["favorite_models"].as_array().into_iter().flatten().map(|model| exact_model(&catalog, &pystr(model))).collect();
        out.insert("favorite_models".into(), json!(picks));
    }
    out
}

/// An unknown `ducky_style` (custom pictures are `custom:<id>`).
fn bad_style(norm: &Fields) -> Option<Value> {
    let style = norm.get("ducky_style").filter(|style| !style.is_null())?;
    let style = pystr(style).trim().to_string();
    (!style.starts_with("custom:") && !STYLES.contains(&style)).then(|| json!({"error": format!("unknown style: {style}"), "valid_styles": STYLES.as_slice()}))
}

/// `save_agent_profile`: a custom ducky, a new id when it has none.
async fn save_custom(api: &Api, profile: Value) -> Result<Value, String> {
    let mut raw = normalize_profile(&profile, false);
    let mut id = s(&raw["id"]).trim().to_string();
    if SHIPPED.contains(&id) {
        return Err("Bundled profiles cannot be saved as custom — use save_agent_profile_override".into());
    }
    if id.is_empty() {
        id = uuid4();
        raw["id"] = json!(id);
    }
    let store = api.repos.store().await.map_err(|e| e.to_string())?;
    let who = api.repos.who().await.map_err(|e| e.to_string())?;
    duckies::save(store, who, id, "custom".into(), raw.clone()).await.map_err(|e| e.to_string())?;
    Ok(raw)
}

/// `save_agent_profile_override`: the person's edits to a shipped ducky.
async fn save_override(api: &Api, id: &str, patch: &Fields) -> Result<Value, String> {
    let store = api.repos.store().await.map_err(|e| e.to_string())?;
    let who = api.repos.who().await.map_err(|e| e.to_string())?;
    let row = duckies::get(store, who.clone(), id.to_string()).await.map_err(|e| e.to_string())?;
    let mut merged = row.filter(|row| row["kind"] == "bundled").map(|row| object(&row["data"])).unwrap_or_default();
    for (key, value) in patch.iter().filter(|(key, _)| PROFILE_FIELDS.contains(&key.as_str())) {
        merged.insert(key.clone(), value.clone());
    }
    // A bloated list heals itself on the next save.
    if let Some(Value::Array(models)) = merged.get("favorite_models") {
        let mut kept: Vec<String> = Vec::new();
        for model in models.iter().map(pystr) {
            if !kept.contains(&model) {
                kept.push(model);
            }
        }
        merged.insert("favorite_models".into(), json!(kept));
    }
    duckies::save(store, who, id.to_string(), "bundled".into(), Value::Object(merged)).await.map_err(|e| e.to_string())?;
    agent_profile(api, id).await?.ok_or_else(|| format!("Not a bundled profile: {id}"))
}

/// `set_profile`: patch a shipped or custom ducky.
async fn set_profile(api: &Api, ducky_id: &str, patch: &Value) -> Result<Value, String> {
    let id = ducky_id.trim();
    if id.is_empty() {
        return Ok(json!({"error": "ducky_id required"}));
    }
    let Some(existing) = agent_profile(api, id).await? else {
        return Ok(json!({"error": format!("profile not found: {id}")}));
    };
    let norm = normalize_patch(patch).await;
    if norm.is_empty() {
        return Ok(json!({"error": "no recognized patch fields"}));
    }
    if let Some(refused) = bad_style(&norm) {
        return Ok(refused);
    }
    let saved = if SHIPPED.iter().any(|shipped| shipped == id) {
        save_override(api, id, &norm).await
    } else {
        let mut whole = object(&existing);
        whole.extend(norm);
        whole.insert("id".into(), json!(id));
        save_custom(api, Value::Object(whole)).await
    };
    match saved {
        Ok(profile) => {
            notify_changed(api);
            Ok(json!({"ok": true, "profile": profile}))
        }
        Err(error) => Ok(json!({"error": error})),
    }
}

/// `_dedupe_profile_name`: "X Copy", "X Copy 2", … against the library (Archive left out).
async fn free_name(api: &Api, base: &str) -> Result<String, String> {
    let taken: Vec<String> = library(api).await?.into_iter().filter(|(_, archived)| !archived).map(|(p, _)| s(&p["name"]).trim().to_lowercase()).collect();
    let base = base.trim();
    let base = if base.is_empty() { "Untitled" } else { base };
    if !taken.contains(&base.to_lowercase()) {
        return Ok(base.to_string());
    }
    let mut n = 2;
    while taken.contains(&format!("{base} {n}").to_lowercase()) {
        n += 1;
    }
    Ok(format!("{base} {n}"))
}

async fn tool<F>(args: &Value, work: F) -> Value
where
    F: std::future::Future<Output = Result<Value, String>>,
{
    answer(work.await.unwrap_or_else(|error| json!({"error": error})), args)
}

pub async fn ducky_list_duckies(args: Value, _who: Value) -> Value {
    tool(&args, async {
        let api = app()?;
        let rows: Vec<Value> = available(api)
            .await?
            .into_iter()
            .map(|p| {
                let personality = s(&p["ducky_personality"]);
                // `_truncate_text(..., 240)`.
                let personality = if personality.chars().count() <= 240 { personality } else { personality.chars().take(239).collect::<String>() + "…" };
                json!({
                    "id": p["id"],
                    "name": p["name"],
                    "style": p["ducky_style"],
                    "when_to_use": if truthy(&p["when_to_use"]) { p["when_to_use"].clone() } else { json!("") },
                    "personality": personality,
                    "disabled_packs": if truthy(&p["disabled_packs"]) { p["disabled_packs"].clone() } else { json!([]) },
                    "disabled_tools": if truthy(&p["disabled_tool_ids"]) { p["disabled_tool_ids"].clone() } else { json!([]) },
                    "kind": p["kind"],
                })
            })
            .collect();
        Ok(json!({"duckies": rows, "count": rows.len()}))
    })
    .await
}

pub async fn ducky_profile_list(args: Value, _who: Value) -> Value {
    tool(&args, async { Ok(json!({"profiles": available(app()?).await?})) }).await
}

pub async fn ducky_profile_get(args: Value, _who: Value) -> Value {
    let id = arg_str(&args, "ducky_id");
    tool(&args, async {
        Ok(match agent_profile(app()?, id.trim()).await? {
            Some(profile) => json!({"profile": profile}),
            None => json!({"error": format!("profile not found: {id}")}),
        })
    })
    .await
}

pub async fn ducky_profile_set(args: Value, _who: Value) -> Value {
    tool(&args, async { set_profile(app()?, &arg_str(&args, "ducky_id"), &args["patch"]).await }).await
}

pub async fn ducky_profile_duplicate(args: Value, who: Value) -> Value {
    tool(&args, async {
        let api = app()?;
        if team_caller(api, &who).await {
            return Ok(json!({"ok": false, "error": USE_EXISTING}));
        }
        let id = arg_str(&args, "ducky_id").trim().to_string();
        let Some(source) = agent_profile(api, &id).await? else {
            return Ok(json!({"error": format!("Profile not found: {id}")}));
        };
        let mut raw: Fields = PROFILE_FIELDS.iter().map(|key| (key.to_string(), source[*key].clone())).collect();
        let name = if truthy(&source["name"]) { pystr(&source["name"]) } else { "Untitled".into() };
        raw.insert("name".into(), json!(free_name(api, &format!("{name} Copy")).await?));
        raw.insert("id".into(), json!(uuid4()));
        raw.insert("kind".into(), json!("custom"));
        match save_custom(api, Value::Object(raw)).await {
            Ok(created) => {
                notify_changed(api);
                Ok(json!({"ok": true, "profile": created}))
            }
            Err(error) => Ok(json!({"error": error})),
        }
    })
    .await
}

pub async fn ducky_profile_create(args: Value, who: Value) -> Value {
    tool(&args, async {
        let api = app()?;
        if team_caller(api, &who).await {
            return Ok(json!({"ok": false, "error": USE_EXISTING}));
        }
        let mut norm = normalize_patch(&args["patch"]).await;
        if let Some(refused) = bad_style(&norm) {
            return Ok(refused);
        }
        let name = arg_str(&args, "name").trim().to_string();
        norm.insert("name".into(), json!(if name.is_empty() { "Untitled".to_string() } else { name }));
        match save_custom(api, Value::Object(norm)).await {
            Ok(created) => {
                notify_changed(api);
                Ok(json!({"ok": true, "profile": created}))
            }
            Err(error) => Ok(json!({"error": error})),
        }
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_patch_merges_as_python_merges_it() {
        let current = json!({"foundation": {"accent": "#111", "bg": ""}, "active_profile_id": "__default__", "sounds": {"volume": 0.5}});
        let patch = Patch::from(&json!({"foundation": {"--bg": "#000", "accent": ""}, "sounds": {"volume": 3, "mapping": {"agent.done": null}}}));
        let next = merge_appearance(&current, &json!({}), &patch).unwrap();
        assert_eq!(next["foundation"], json!({"bg": "#000"}));
        assert_eq!(next["sounds"], json!({"volume": 1.0, "mapping": {"agent.done": ""}}));
        let bad = Patch::from(&json!({"foundation": {"glow": "1"}}));
        assert_eq!(merge_appearance(&current, &json!({}), &bad).unwrap_err(), "foundation: 'glow' isn't one of ['accent', 'bg', 'surface', 'text', 'border']");
        let skin = Patch::from(&json!({"skin_id": "plugin:a:b"}));
        let catalog = json!({"skins": [{"id": "plugin:a:b"}]});
        assert!(merge_appearance(&current, &catalog, &skin).unwrap_err().starts_with("A skin only stays on"));
    }

    #[test]
    fn a_theme_is_found_by_id_name_or_own_id() {
        let profiles = [json!({"id": "__default__", "name": "Default"}), json!({"id": "__plugin__:p:neon", "name": "Neon"}), json!({"id": "u1", "name": "neon"})];
        assert_eq!(resolve_profile_id("u1", &profiles).as_deref(), Some("u1"));
        assert_eq!(resolve_profile_id("DEFAULT", &profiles).as_deref(), Some("__default__"));
        assert_eq!(resolve_profile_id("neon", &profiles).as_deref(), Some("__plugin__:p:neon"));
        assert_eq!(resolve_profile_id(" ", &profiles), None);
    }
}
