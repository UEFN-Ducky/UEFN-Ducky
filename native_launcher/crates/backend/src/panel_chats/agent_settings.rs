//! `save_agent_settings(patch)` (`panel_api_settings.py`): Settings → Agent and its tabs,
//! and AI file protection (`ai_ignore.save_user_policy`), which saves on its own.
//!
//! Start with Windows and the `uefn-ducky://` link (`autostart` crate): the switch writes
//! the sign-in entry before it is saved, and [`register_at_start`] puts both back at each
//! start. Only the installed Ducky writes them.
//!
//! ponytail: what the Python save also did and Rust has no part of yet: the Discord
//! plugin's default bot mirror of the legacy Discord fields, the process's workspace env
//! and the coding-agent detect / conversation / file-list caches (Rust keeps none of them).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{json, Map, Value};

use super::send::{contributed, registry, resolve_agent};
use crate::agent::cli::agents::patch_coding_agents;
use crate::agent::providers::models::Catalog;
use crate::agent::turn::state::RUNS;
use crate::api::Api;
use crate::store::pyjson::{pystr, truthy};

type Fields = Map<String, Value>;

const PROTECTION: [&str; 2] = ["ai_ignore_patterns", "ai_ignore_strict"];
const SAVED: &str = "Saved — keys encrypted in credentials.dat";
const MASK: &str = "••••••••";
/// `DEFAULT_MAKER_SETTINGS`.
const MAKERS: [&str; 4] = ["default_image_provider", "default_mesh_provider", "default_video_provider", "default_music_provider"];
const BOOLS: [&str; 5] = ["allow_settings_write", "allow_agent_clicks", "allow_see_uefn", "allow_see_other_programs", "allow_everything_all_chats"];
const LATER_BOOLS: [&str; 3] = ["first_open_tours", "show_me_autoplay", "pc_memory_warnings"];

/// `protection_lock`: one protection save at a time.
static PROTECTION_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// `str(value or "").strip()`.
fn text(value: &Value) -> String {
    if truthy(value) { pystr(value).trim().to_string() } else { String::new() }
}

/// `float(value)`; None where Python raises.
fn py_float(value: &Value) -> Option<f64> {
    match value {
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// `int(value)`; None where Python raises.
fn py_int(value: &Value) -> Option<i64> {
    match value {
        Value::Bool(b) => Some(i64::from(*b)),
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f.trunc() as i64)),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// `max(lo, min(hi, float(value)))`, `default` where `float` raises (NaN ends at `hi`, as `min` leaves it).
fn clamp_float(value: &Value, lo: f64, hi: f64, default: f64) -> Value {
    json!(py_float(value).map_or(default, |f| if f.is_nan() { hi } else { f.clamp(lo, hi) }))
}

fn clamp_int(value: &Value, lo: i64, hi: i64, default: i64) -> Value {
    json!(py_int(value).map_or(default, |n| n.clamp(lo, hi)))
}

/// `_patch_bool`: "false" is false.
fn patch_bool(value: &Value) -> bool {
    match value {
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => matches!(s.trim().to_lowercase().as_str(), "1" | "true" | "yes" | "on"),
        other => truthy(other),
    }
}

fn one_of(value: &Value, allowed: &[&str], default: &str, lower: bool) -> Value {
    let raw = if truthy(value) { pystr(value) } else { default.to_string() };
    let raw = if lower { raw.trim().to_lowercase() } else { raw.trim().to_string() };
    json!(if allowed.contains(&raw.as_str()) { raw } else { default.to_string() })
}

/// `favorite_models.parse_selection`: `(backend, model)` for a qualified pick the plugins know.
fn parse_selection(catalog: &Catalog, raw: &str) -> Option<(String, String)> {
    let (backend, model) = raw.trim().split_once(':')?;
    let (backend, mut model) = (backend.trim().to_lowercase().replace('-', "_"), model.trim().to_string());
    if backend.is_empty() || model.is_empty() || !(catalog.coding_agents.contains(&backend) || catalog.api_backends.contains(&backend)) {
        return None;
    }
    if let Some(to) = catalog.aliases.get(&backend).and_then(|names| names.get(&model)).map(|to| to.trim()).filter(|to| !to.is_empty()) {
        model = to.to_string();
    }
    (model.to_lowercase() != "default").then_some((backend, model))
}

pub(super) async fn save_agent_settings(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let patch = args.get("patch").and_then(Value::as_object).cloned().unwrap_or_default();
    if patch.keys().any(|k| PROTECTION.contains(&k.as_str())) {
        if patch.keys().any(|k| !PROTECTION.contains(&k.as_str())) {
            return Err("Save AI file protection separately from other settings.".into());
        }
        return save_protection(&api, &patch).await;
    }
    let s = crate::api::settings::load(&api).await?;
    let has = |key: &str| patch.contains_key(key);
    let get = |key: &str| patch.get(key).unwrap_or(&Value::Null);
    let mut out = Fields::new();
    let mut put = |key: &str, value: Value| drop(out.insert(key.to_string(), value));

    for key in BOOLS.into_iter().filter(|k| has(k)) {
        put(key, json!(truthy(get(key))));
    }
    if has("usage_stats") {
        put("usage_stats", json!(truthy(get("usage_stats"))));
    }
    if truthy(get("agent_provider")) {
        put("agent_provider", json!(pystr(get("agent_provider"))));
    }
    if truthy(get("agent_model")) {
        put("agent_model", json!(pystr(get("agent_model"))));
    }
    if has("default_model") {
        let picked = text(get("default_model"));
        put("default_model", json!(picked));
        let catalog = super::conversations::model_catalog().await;
        match parse_selection(&catalog, &picked) {
            None => put("agent_model", json!("")),
            Some((backend, model)) => {
                put("agent_model", json!(model));
                if catalog.coding_agents.contains(&backend) {
                    put("default_coding_agent", json!(resolve_agent(&backend).await));
                } else {
                    put("agent_provider", json!(backend));
                }
            }
        }
    }
    if has("agent_api_keys") {
        let keys = get("agent_api_keys").as_array().cloned().unwrap_or_default();
        let set: std::collections::BTreeSet<String> = keys.iter().map(|p| pystr(p).trim().to_lowercase()).filter(|p| !p.is_empty()).collect();
        put("agent_api_keys", json!(set));
    }
    if has("uefn_project_root") {
        let raw = text(get("uefn_project_root"));
        put("uefn_project_root", json!(if raw.is_empty() { raw } else { crate::api::project_paths::normalize(&raw) }));
    }
    for key in ["verse_diagnostics_cache_enabled", "verse_diagnostics_auto_check", "show_hidden_project_files", "terminals_enabled", "prompt_caching_enabled", "freeze_prompt_prefix", "anthropic_extended_cache_ttl"] {
        if has(key) {
            put(key, json!(truthy(get(key))));
        }
    }
    if has("default_coding_agent") {
        let raw = if truthy(get("default_coding_agent")) { pystr(get("default_coding_agent")) } else { "ducky".into() };
        put("default_coding_agent", json!(resolve_agent(&raw).await));
    }
    if get("coding_agents").is_object() {
        let agents = registry(contributed("llm_coding_agents").await);
        put("coding_agents", Value::Object(patch_coding_agents(&agents, s.get("coding_agents"), get("coding_agents"))));
    }
    if has("voice_enabled") {
        put("voice_enabled", json!(truthy(get("voice_enabled"))));
    }
    if has("voice_spoken_style") {
        put("voice_spoken_style", one_of(get("voice_spoken_style"), &["summary", "speak_along"], "summary", false));
    }
    for key in ["voice_summary_model", "voice_default_voice"] {
        if has(key) {
            put(key, json!(text(get(key))));
        }
    }
    if has("voice_default_speed") {
        put("voice_default_speed", clamp_float(get("voice_default_speed"), 0.25, 4.0, 1.0));
    }
    if has("voice_live_auto_send") {
        put("voice_live_auto_send", json!(truthy(get("voice_live_auto_send"))));
    }
    if has("voice_process_talk") {
        put("voice_process_talk", clamp_float(get("voice_process_talk"), 0.0, 1.0, 0.7));
    }
    if has("voice_stt_provider") {
        let stt = text(get("voice_stt_provider")).to_lowercase();
        put("voice_stt_provider", json!(if ["openai", "webspeech", "whisper"].contains(&stt.as_str()) { stt } else { String::new() }));
    }
    if has("mic_permission") {
        put("mic_permission", one_of(get("mic_permission"), &["ask", "allow", "block"], "ask", false));
    }
    for key in ["mic_device_id", "output_device_id"] {
        if has(key) {
            put(key, json!(text(get(key))));
        }
    }
    if has("tts_volume") {
        put("tts_volume", clamp_float(get("tts_volume"), 0.0, 1.0, 1.0));
    }
    for key in ["audio_muted", "memory_auto_compress", "prompt_dedupe_exact_blocks"] {
        if has(key) {
            put(key, json!(truthy(get(key))));
        }
    }
    if has("memory_keep_last_messages") {
        put("memory_keep_last_messages", clamp_int(get("memory_keep_last_messages"), 1, 100, 20));
    }
    if has("memory_compress_messages") {
        put("memory_compress_messages", clamp_int(get("memory_compress_messages"), 2, i64::MAX, 40));
    }
    if has("memory_compress_tokens") {
        put("memory_compress_tokens", clamp_int(get("memory_compress_tokens"), 1000, i64::MAX, 80_000));
    }
    if has("memory_index_max_chars") {
        put("memory_index_max_chars", clamp_int(get("memory_index_max_chars"), 200, 20_000, 8_000));
    }
    if has("memory_summary_model") {
        put("memory_summary_model", json!(text(get("memory_summary_model"))));
    }
    for key in ["chat_auto_title", "chat_mentions_enabled", "chat_slash_references_enabled"] {
        if has(key) {
            put(key, json!(truthy(get(key))));
        }
    }
    if has("chat_title_model") {
        put("chat_title_model", json!(text(get("chat_title_model"))));
    }
    for key in MAKERS.into_iter().filter(|k| has(k)) {
        put(key, json!(text(get(key))));
    }
    if has("team_send_delay_s") || has("team_poll_s") {
        let pick = |key: &str| patch.get(key).unwrap_or_else(|| s.get(key)).clone();
        let (delay, poll) = crate::plugins::team::clamp_team_settings(&pick("team_send_delay_s"), &pick("team_poll_s"));
        put("team_send_delay_s", json!(delay));
        put("team_poll_s", json!(poll));
    }
    if has("web_access") {
        put("web_access", one_of(get("web_access"), &["off", "ask", "on"], "ask", true));
    }
    if has("follow_code_enabled") {
        put("follow_code_enabled", json!(patch_bool(get("follow_code_enabled"))));
    }
    if has("follow_code_speed") {
        put("follow_code_speed", one_of(get("follow_code_speed"), &["slow", "normal", "fast", "instant"], "normal", false));
    }
    if has("follow_code_split_beside_chat") {
        put("follow_code_split_beside_chat", json!(patch_bool(get("follow_code_split_beside_chat"))));
    }
    for key in LATER_BOOLS.into_iter().filter(|k| has(k)) {
        put(key, json!(truthy(get(key))));
    }
    // Saved only once the system took it (`autostart.apply`); a copy that isn't the
    // install changes nothing and says so.
    let autostart_error = if has("start_with_windows") {
        let on = truthy(get("start_with_windows"));
        let versions = api.repos.data_dir().join("versions");
        if tokio::task::spawn_blocking(move || set_sign_in(&versions, on)).await.unwrap_or(false) {
            put("start_with_windows", json!(on));
            ""
        } else {
            "Could not change start with Windows"
        }
    } else {
        ""
    };
    if has("walkthrough_completed") {
        let done: Fields = get("walkthrough_completed").as_object().into_iter().flatten().filter(|(_, v)| truthy(v)).map(|(k, _)| (k.clone(), json!(true))).collect();
        put("walkthrough_completed", Value::Object(done));
    }

    let store = api.repos.store().await.map_err(|e| e.0)?;
    let set_key = |name: String, value: String| async move { crate::agent::providers::secrets::set_key(store, &name, &value).await.map_err(|e| e.0) };
    for key in ["discord_name", "discord_allowed_ids"].into_iter().filter(|k| has(k)) {
        set_key(key.into(), text(get(key))).await?;
    }
    let keys = get("keys").as_object().cloned().unwrap_or_default();
    for (provider, value) in &keys {
        let value = text(value);
        if !value.is_empty() && value != MASK {
            set_key(provider.clone(), value).await?;
        }
    }

    let changed: Fields = out.into_iter().filter(|(key, value)| s.get(key) != value).collect();
    let root = changed.get("uefn_project_root").map_or_else(|| text(s.get("uefn_project_root")), text);
    if !changed.is_empty() {
        api.repos.settings().await.map_err(|e| e.0)?.save_fields(changed, Fields::new(), None).await.map_err(|e| e.0)?;
    }
    if has("usage_stats") {
        crate::api::usage_events::set_enabled(&api, truthy(get("usage_stats"))).await;
    }
    if !root.is_empty() {
        crate::bridge::deploy::deploy_in_background(Arc::clone(&api), PathBuf::from(root));
    }
    if has("discord_name") || has("discord_allowed_ids") || keys.contains_key("discord") || keys.contains_key("discord_guild") {
        api.publish(vec![json!({"type": "discord_changed"})]);
    }
    Ok(if autostart_error.is_empty() { json!(SAVED) } else { json!({"ok": false, "error": autostart_error}) })
}

/// The installed Ducky, or None for any other copy (a sandbox, a test, a portable copy, a
/// source run): `install::info` decides whether this copy belongs to the install.
fn installed_here(versions: &Path) -> Option<autostart::Installed> {
    // Never the person's own entries from a unit test, whatever program started it.
    if cfg!(test) {
        return None;
    }
    let info = crate::api::app_info::install::info(versions);
    let sandbox = std::env::var("DUCKY_SANDBOX").ok();
    let appimage = std::env::var_os("APPIMAGE").map(PathBuf::from);
    let exe = std::env::current_exe().ok();
    let location = info["install_location"].as_str().filter(|_| info["installed"] == true).map(Path::new);
    autostart::Installed::find(&autostart::Host {
        os: std::env::consts::OS,
        sandbox: sandbox.as_deref(),
        install_location: location,
        install_kind: info["install_kind"].as_str(),
        appimage: appimage.as_deref(),
        exe: exe.as_deref(),
    })
}

/// Start at sign-in on or off. Blocking. True when the system now matches.
fn set_sign_in(versions: &Path, on: bool) -> bool {
    installed_here(versions).is_some_and(|installed| autostart::apply_sign_in(&installed, on, autostart::system_registry(), autostart::Places::from_env().as_ref()))
}

/// `start_with_windows` as saved: on until the person turns it off.
fn saved_on(value: &Value) -> bool {
    value.is_null() || truthy(value)
}

/// `_register_shell_integrations` for the installed Ducky: the `uefn-ducky://` link, Ducky
/// under Open with, then the sign-in entry (`on`: None leaves it as it is). Blocking.
fn register_all(installed: &autostart::Installed, on: Option<bool>, reg: &dyn autostart::Hkcu, places: Option<&autostart::Places>) {
    autostart::register_link(installed, reg, places);
    autostart::register_open_with(installed, reg);
    if let Some(on) = on {
        autostart::apply_sign_in(installed, on, reg, places);
    }
}

/// At start-up (`_register_shell_integrations`): the `uefn-ducky://` link and Open with name
/// this install and the sign-in entry follows the saved setting. Only the installed Ducky
/// writes them; any other copy changes nothing. Never fails.
pub async fn register_at_start(api: &Arc<Api>) {
    // Unreadable settings leave the sign-in entry as it is; the link is written anyway.
    let on = crate::api::settings::load(api).await.ok().map(|s| saved_on(s.get("start_with_windows")));
    let versions = api.repos.data_dir().join("versions");
    let _ = tokio::task::spawn_blocking(move || {
        let Some(installed) = installed_here(&versions) else { return };
        register_all(&installed, on, autostart::system_registry(), autostart::Places::from_env().as_ref());
    })
    .await;
}

/// `save_user_policy`: the AI ignore list and strict mode. Changing them waits for every
/// agent to stop, except turning strict mode off.
async fn save_protection(api: &Api, patch: &Fields) -> Result<Value, String> {
    let _held = PROTECTION_LOCK.lock().await;
    let disabling_strict = patch.len() == 1 && patch.get("ai_ignore_strict") == Some(&Value::Bool(false));
    if !RUNS.live_run_ids().is_empty() && !disabling_strict {
        return Err("Stop active agents before changing AI file protection.".into());
    }
    let mut fields = Fields::new();
    if let Some(rules) = patch.get("ai_ignore_patterns") {
        fields.insert("ai_ignore_patterns".into(), json!(crate::files::ignore::normalize_rules(rules)?));
    }
    if let Some(strict) = patch.get("ai_ignore_strict") {
        let strict = strict.as_bool().ok_or("ai_ignore_strict must be a boolean")?;
        fields.insert("ai_ignore_strict".into(), json!(strict));
    }
    api.repos.settings().await.map_err(|e| e.0)?.save_fields(fields, Fields::new(), None).await.map_err(|e| e.0)?;
    // The catalog's revision is a hash of its rows, so the tools strict mode hides re-list
    // without a bump (`bump_catalog_revision`).
    Ok(json!("Saved AI ignore list."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_clamp_and_fall_back_as_python_does() {
        assert_eq!(clamp_float(&json!("9"), 0.25, 4.0, 1.0), json!(4.0));
        assert_eq!(clamp_float(&json!(null), 0.25, 4.0, 1.0), json!(1.0));
        assert_eq!(clamp_int(&json!(3.9), 1, 100, 20), json!(3));
        assert_eq!(clamp_int(&json!("x"), 1, 100, 20), json!(20));
        assert!(!patch_bool(&json!("false")) && patch_bool(&json!(" On ")));
        assert_eq!(one_of(&json!(" ON "), &["off", "ask", "on"], "ask", true), json!("on"));
    }

    #[test]
    fn start_with_windows_is_on_until_turned_off() {
        assert!(saved_on(&Value::Null) && saved_on(&json!(true)));
        assert!(!saved_on(&json!(false)) && !saved_on(&json!("")));
    }

    /// HKCU in memory, every write logged.
    #[derive(Default)]
    struct FakeHkcu {
        values: std::cell::RefCell<std::collections::BTreeMap<(String, String), String>>,
        writes: std::cell::RefCell<Vec<String>>,
    }

    impl autostart::Hkcu for FakeHkcu {
        fn get(&self, key: &str, name: &str) -> Option<String> {
            self.values.borrow().get(&(key.to_string(), name.to_string())).cloned()
        }
        fn set(&self, key: &str, name: &str, data: &str) -> bool {
            self.writes.borrow_mut().push(format!("{key} {name}"));
            self.values.borrow_mut().insert((key.into(), name.into()), data.into());
            true
        }
        fn remove(&self, key: &str, name: &str) -> bool {
            self.writes.borrow_mut().push(format!("remove {key} {name}"));
            self.values.borrow_mut().remove(&(key.to_string(), name.to_string()));
            true
        }
    }

    #[test]
    #[allow(clippy::disallowed_methods)] // a plain test thread, no async worker
    fn a_start_offers_ducky_under_open_with_once() {
        let root = std::env::temp_dir().join(format!("ducky-agent-settings-install-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("UEFN-Ducky.exe"), b"MZ").unwrap();
        let installed = autostart::Installed::find(&autostart::Host { os: "windows", install_location: Some(root.as_path()), ..autostart::Host::default() }).unwrap();
        let reg = FakeHkcu::default();
        register_all(&installed, Some(true), &reg, None);
        let app = r"Software\Classes\Applications\UEFN-Ducky.exe";
        for (key, name) in [(app.to_string(), "FriendlyAppName"), (format!(r"{app}\SupportedTypes"), ".*"), (format!(r"{app}\shell\open\command"), ""), (r"Software\Classes\*\OpenWithList\UEFN-Ducky.exe".to_string(), "")] {
            assert!(autostart::Hkcu::get(&reg, &key, name).is_some(), "Open with: {key} {name}");
        }
        assert!(autostart::Hkcu::get(&reg, r"Software\Classes\uefn-ducky\shell\open\command", "").is_some(), "the link");
        assert!(autostart::Hkcu::get(&reg, autostart::RUN_KEY, autostart::VALUE_NAME).is_some_and(|run| run.ends_with(" --background")), "the sign-in entry");
        // The next start finds everything in place and writes nothing.
        let first = reg.writes.borrow().len();
        register_all(&installed, Some(true), &reg, None);
        assert_eq!(reg.writes.borrow().len(), first);
        // Unreadable settings leave the sign-in entry alone; Open with is still offered.
        let fresh = FakeHkcu::default();
        register_all(&installed, None, &fresh, None);
        assert!(autostart::Hkcu::get(&fresh, app, "FriendlyAppName").is_some() && autostart::Hkcu::get(&fresh, autostart::RUN_KEY, autostart::VALUE_NAME).is_none());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_test_never_writes_the_sign_in_entry() {
        // A unit test is no install: the switch reports it could not change, and nothing is written.
        let versions = std::env::temp_dir().join("ducky-agent-settings-no-versions");
        assert!(installed_here(&versions).is_none());
        assert!(!set_sign_in(&versions, true) && !set_sign_in(&versions, false));
    }

    #[test]
    fn a_selection_needs_a_known_backend() {
        let mut catalog = Catalog::default();
        assert_eq!(parse_selection(&catalog, "openai:gpt"), None);
        catalog.api_backends.insert("openai".into());
        assert_eq!(parse_selection(&catalog, " OpenAI : gpt "), Some(("openai".into(), "gpt".into())));
        assert_eq!(parse_selection(&catalog, "openai:default"), None);
    }
}
