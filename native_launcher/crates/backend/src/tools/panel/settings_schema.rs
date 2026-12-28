//! The settings tools (`panel_settings.py`): the schema (`frontend/settings_schema.py`),
//! a read, and a whitelisted, type-checked write through the settings rows.
//!
//! The schema is `settings_schema.json`, generated from Python's `settings_schema()` and
//! checked against it by `test_tools_settings.py`; `port`'s default is the running panel's.
//!
//! ponytail: a write runs the parts of `PanelSettings.validate()` that touch settable fields;
//! the rest of `validate()` (other fields' clamps) is not rerun on save, as in
//! `api::settings::save`. `default_coding_agent` keeps its trimmed id (Python's branch while
//! plugins load); aliases are resolved where the id is used.

use std::collections::HashMap;
use std::sync::LazyLock;

use serde_json::{json, Map, Value};

use crate::api::Api;
use crate::store::pyjson::{float_repr, pystr, repr, truthy};
use crate::store::settings::Fields;
use crate::tools::core::{answer, arg_bool, tool_json};
use crate::tools::Run;

static SCHEMA: LazyLock<Value> = LazyLock::new(|| serde_json::from_str(include_str!("settings_schema.json")).expect("settings_schema.json"));

const WRITES_OFF: &str = "settings writes disabled (allow_settings_write is off — re-enable in Settings → General → Permissions and rules)";
const BUILT_IN_GATEWAYS: [&str; 4] = ["anthropic", "gemini", "openai", "ollama"];

/// The tools here, in `tools::table()`'s shape.
pub fn tools() -> HashMap<&'static str, Run> {
    HashMap::from([
        ("ducky_settings_schema", (|args, _| Box::pin(run("ducky_settings_schema", args))) as Run),
        ("ducky_settings_get", |args, _| Box::pin(run("ducky_settings_get", args))),
        ("ducky_settings_set", |args, _| Box::pin(run("ducky_settings_set", args))),
    ])
}

async fn run(name: &'static str, args: Value) -> Value {
    let out = work(name, &args).await.map(|out| tool_json(&out, arg_bool(&args, "pretty")));
    answer(name, out)
}

async fn work(name: &str, args: &Value) -> Result<Value, String> {
    if name == "ducky_settings_schema" {
        return Ok(schema());
    }
    let api = crate::bridge::island_host::app().ok_or("settings unavailable: this is not the app process")?;
    if name == "ducky_settings_get" {
        return get(api, args).await;
    }
    let patch = args.get("patch").filter(|p| truthy(p)).cloned().unwrap_or(json!({}));
    apply_patch(api, &patch, arg_bool(args, "dry_run")).await
}

/// The listener port this panel runs on (`PANEL_LISTENER_PORT`).
fn listener_port() -> i64 {
    crate::workflows::nodes::files::page_port(&crate::app_data_dir()) + 1
}

fn fields() -> &'static Map<String, Value> {
    static EMPTY: LazyLock<Map<String, Value>> = LazyLock::new(Map::new);
    SCHEMA["fields"].as_object().unwrap_or(&EMPTY)
}

/// `settings_schema()`.
pub fn schema() -> Value {
    let mut out = SCHEMA.clone();
    out["fields"]["port"]["default"] = json!(listener_port());
    out
}

/// `settable_keys()`, sorted.
pub fn settable_keys() -> Vec<String> {
    let mut keys: Vec<String> = fields().iter().filter(|(_, f)| f["settable"] == true).map(|(k, _)| k.clone()).collect();
    keys.sort();
    keys
}

/// Every stored field's default, for the rows' "equal to its default" rule.
fn defaults() -> Fields {
    fields().iter().filter(|(k, _)| k.as_str() != "port").map(|(k, f)| (k.clone(), f["default"].clone())).collect()
}

/// `f"{x:g}"` for a range bound.
fn g(value: &Value) -> String {
    match value.as_f64() {
        Some(x) if x.fract() == 0.0 && x.abs() < 1e16 => format!("{}", x as i64),
        Some(x) => float_repr(x),
        None => pystr(value),
    }
}

/// `int(value)` as Python takes it from JSON.
fn py_int(value: &Value) -> Option<i64> {
    match value {
        Value::Bool(b) => Some(i64::from(*b)),
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().filter(|x| x.is_finite()).map(|x| x.trunc() as i64)),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// `float(value)` as Python takes it from JSON.
fn py_float(value: &Value) -> Option<f64> {
    match value {
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// `_coerce`: the patch value as the field's declared type; an error for a bad enum or number.
pub fn coerce(name: &str, value: &Value) -> Result<Value, String> {
    let field = fields().get(name).cloned().unwrap_or(json!({}));
    let out = match field["type"].as_str().unwrap_or("object") {
        "bool" => match value {
            Value::Bool(_) => value.clone(),
            Value::Number(n) => json!(n.as_f64().is_some_and(|x| x != 0.0)),
            Value::String(s) => json!(["1", "true", "yes", "on"].contains(&s.trim().to_lowercase().as_str())),
            _ => return Err(format!("{name}: expected bool")),
        },
        "int" => json!(py_int(value).ok_or(format!("{name}: expected int"))?),
        "float" => json!(py_float(value).ok_or(format!("{name}: expected number"))?),
        "str" => json!(pystr(value)),
        _ => value.clone(),
    };
    if let Some(choices) = field["enum"].as_array() {
        if !choices.contains(&out) {
            return Err(format!("{name}: must be one of {}", repr(&field["enum"])));
        }
    }
    let (low, high) = (&field["min"], &field["max"]);
    if let (Some(lo), Some(hi)) = (low.as_f64(), high.as_f64()) {
        if !out.as_f64().is_some_and(|x| lo <= x && x <= hi) {
            return Err(format!("{name}: must be {}–{}", g(low), g(high)));
        }
    }
    Ok(out)
}

/// `[a-z][a-z0-9_]{1,47}`: a gateway-shaped id.
fn gateway_id(id: &str) -> bool {
    let mut chars = id.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && (2..=48).contains(&id.len())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// `PanelSettings.validate()` on the patched fields: a refusal, else the values it keeps.
pub fn validate(values: &mut Map<String, Value>) -> Result<(), String> {
    for (key, value) in values.iter_mut() {
        let number = py_float(value);
        let clamp = |lo: f64, hi: f64, fallback: f64| json!(number.map_or(fallback, |x| x.clamp(lo, hi)));
        match key.as_str() {
            "agent_provider" => {
                let id = pystr(value);
                if !id.is_empty() && !BUILT_IN_GATEWAYS.contains(&id.as_str()) && !gateway_id(&id) {
                    return Err("agent_provider must be empty or a gateway id".into());
                }
            }
            "tts_volume" => *value = clamp(0.0, 1.0, 1.0),
            "voice_process_talk" => *value = clamp(0.0, 1.0, 0.7),
            "uefn_memory_growth_limit_gb" => *value = clamp(0.1, 64.0, 4.0),
            "sandbox_memory_budget_gb" | "sandbox_cluster_memory_gb" | "sandbox_apps_memory_gb" => *value = clamp(0.0, 64.0, 0.0),
            "sandbox_cpu_budget" | "sandbox_cluster_cpu_budget" | "sandbox_apps_cpu_budget" => *value = json!(number.map_or(0, |x| x.clamp(0.0, 64.0) as i64)),
            "sandbox_idle_stop_minutes" => *value = json!(number.map_or(10, |x| x.clamp(1.0, 240.0) as i64)),
            "sandbox_vm_disk_gb" | "sandbox_cleanup_gb" => *value = json!(number.map_or(0, |x| x.clamp(0.0, 2048.0) as i64)),
            "sandbox_cleanup_days" => *value = json!(number.map_or(0, |x| x.clamp(0.0, 365.0) as i64)),
            "sandbox_data_dir" => *value = json!(if truthy(value) { pystr(value).trim().to_string() } else { String::new() }),
            "sandbox_project_budgets" => *value = crate::sandbox::settings::checked_projects(value)?,
            "sandbox_autostart" | "sandbox_certs" if !value.is_array() => return Err(format!("{key}: expected a list")),
            "sandbox_proxy" | "sandbox_mirrors" | "sandbox_notices" if !value.is_object() => return Err(format!("{key}: expected an object")),
            "sandbox_proxy" | "sandbox_mirrors" => crate::sandbox::settings::no_password(key, value)?,
            "voice_live_model" | "mic_device_id" | "output_device_id" => *value = json!(if truthy(value) { pystr(value).trim().to_string() } else { String::new() }),
            "voice_stt_provider" => {
                let stt = if truthy(value) { pystr(value).trim().to_lowercase() } else { String::new() };
                *value = json!(if ["openai", "webspeech", "whisper"].contains(&stt.as_str()) { stt } else { String::new() });
            }
            "default_coding_agent" => {
                let raw = if truthy(value) { pystr(value).trim().to_string() } else { "ducky".to_string() };
                *value = json!(if raw.is_empty() { "ducky".to_string() } else { raw });
            }
            _ => {}
        }
    }
    Ok(())
}

/// `ducky_settings_get`: every field but the private ones, or only `keys`.
async fn get(api: &Api, args: &Value) -> Result<Value, String> {
    let loaded = crate::api::settings::load(api).await?;
    let wanted: Option<Vec<String>> = args.get("keys").filter(|k| truthy(k)).and_then(Value::as_array).map(|keys| keys.iter().map(pystr).collect());
    let mut data = Map::new();
    for name in fields().keys().filter(|k| !k.starts_with('_')) {
        if wanted.as_ref().is_some_and(|w| !w.contains(name)) {
            continue;
        }
        let value = if name == "port" { json!(listener_port()) } else { loaded.get(name).clone() };
        data.insert(name.clone(), value);
    }
    Ok(json!({"settings": data}))
}

/// `apply_settings_patch`: `{before, after, restart_required}`, or `{error}`.
pub async fn apply_patch(api: &Api, patch: &Value, dry_run: bool) -> Result<Value, String> {
    let Some(patch) = patch.as_object().filter(|p| !p.is_empty()) else {
        return Ok(json!({"error": "patch must be a non-empty object"}));
    };
    let loaded = crate::api::settings::load(api).await?;
    if !truthy(loaded.get("allow_settings_write")) {
        return Ok(json!({"error": WRITES_OFF}));
    }
    let allowed = settable_keys();
    let unknown: Vec<Value> = patch.keys().filter(|k| !allowed.contains(k)).map(|k| json!(k)).collect();
    if !unknown.is_empty() {
        return Ok(json!({"error": format!("not settable: {}", repr(&Value::Array(unknown))), "settable": allowed}));
    }
    let mut before = Map::new();
    let mut after = Map::new();
    for (key, value) in patch {
        before.insert(key.clone(), loaded.get(key).clone());
        match coerce(key, value) {
            Ok(out) => after.insert(key.clone(), out),
            Err(message) => return Ok(json!({"error": message})),
        };
    }
    if let Err(message) = validate(&mut after) {
        return Ok(json!({"error": format!("invalid: {message}")}));
    }
    let restart: Vec<&String> = after.keys().filter(|k| fields()[k.as_str()]["restart_required"] == true).collect();
    let mut out = json!({"before": before, "after": after, "restart_required": restart});
    if dry_run {
        out["dry_run"] = json!(true);
        return Ok(out);
    }
    save(api, &after).await?;
    Ok(out)
}

/// The end of a write: save the checked values, then tell the panel which keys changed.
pub async fn save(api: &Api, after: &Map<String, Value>) -> Result<(), String> {
    let repo = api.repos.settings().await.map_err(crate::api::settings::failed)?;
    repo.save_fields(after.clone(), defaults(), None).await.map_err(crate::api::settings::failed)?;
    api.publish(vec![json!({"type": "settings_changed", "keys": after.keys().collect::<Vec<_>>()})]);
    // A sandbox budget counts from this save on (`sandbox_limits`, the watchdog), not from
    // the next start: both writers of these fields end here (`sandbox_set_budget`, the settings tool).
    if after.keys().any(|key| key.starts_with("sandbox_")) {
        crate::sandbox::resource_control::budget_changed(api).await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sandbox_fields_are_settable_within_their_ranges() {
        let keys = settable_keys();
        for (name, low, high) in [
            ("sandbox_memory_budget_gb", 0.0, 64.0),
            ("sandbox_cpu_budget", 0.0, 64.0),
            ("sandbox_cluster_memory_gb", 0.0, 64.0),
            ("sandbox_cluster_cpu_budget", 0.0, 64.0),
            ("sandbox_apps_memory_gb", 0.0, 64.0),
            ("sandbox_apps_cpu_budget", 0.0, 64.0),
            ("sandbox_idle_stop_minutes", 1.0, 240.0),
        ] {
            assert!(keys.contains(&name.to_string()), "{name} settable");
            assert_eq!(fields()[name]["tab"], "Agent");
            assert!(coerce(name, &json!(low)).is_ok() && coerce(name, &json!(high)).is_ok(), "{name} ends");
            assert!(coerce(name, &json!(low - 1.0)).is_err() && coerce(name, &json!(high + 1.0)).is_err(), "{name} outside");
        }
        assert_eq!(coerce("sandbox_memory_budget_gb", &json!(6)).unwrap(), json!(6.0));
        assert_eq!(coerce("sandbox_cpu_budget", &json!("4")).unwrap(), json!(4));
        assert_eq!(fields()["sandbox_idle_stop_minutes"]["default"], json!(10));
        let mut values = Map::new();
        values.insert("sandbox_cpu_budget".into(), json!(99));
        values.insert("sandbox_idle_stop_minutes".into(), json!(0));
        values.insert("sandbox_apps_memory_gb".into(), json!(70.5));
        validate(&mut values).unwrap();
        assert_eq!(values["sandbox_cpu_budget"], json!(64));
        assert_eq!(values["sandbox_idle_stop_minutes"], json!(1));
        assert_eq!(values["sandbox_apps_memory_gb"], json!(64.0));
    }

    #[test]
    fn what_opens_the_sandbox_is_never_settable_by_an_agent() {
        let keys = settable_keys();
        for name in [
            "sandbox_data_dir", "sandbox_vm_disk_gb", "sandbox_cleanup_days", "sandbox_cleanup_gb", "sandbox_autostart",
            "sandbox_slow_vm", "sandbox_project_budgets", "sandbox_proxy", "sandbox_certs", "sandbox_mirrors",
            "sandbox_home_ports", "sandbox_own_kubectl", "sandbox_engine_door", "sandbox_notices",
        ] {
            assert!(fields().contains_key(name), "{name} is declared");
            assert!(!keys.contains(&name.to_string()), "{name} is the person's own");
        }
    }

    #[test]
    fn the_sandbox_shapes_are_checked_and_no_password_is_kept() {
        let check = |key: &str, value: Value| {
            let mut values = Map::from_iter([(key.to_string(), value)]);
            validate(&mut values).map(|()| values[key].clone())
        };
        assert_eq!(check("sandbox_vm_disk_gb", json!(9999)).unwrap(), json!(2048));
        assert_eq!(check("sandbox_cleanup_days", json!(-3)).unwrap(), json!(0));
        assert!(check("sandbox_certs", json!({})).is_err());
        assert!(check("sandbox_notices", json!([])).is_err());
        assert!(check("sandbox_proxy", json!({"http": "http://proxy.local:3128"})).is_ok());
        assert!(check("sandbox_proxy", json!({"http": "http://me:pw@proxy.local:3128"})).is_err());
        assert!(check("sandbox_proxy", json!({"password": "pw"})).is_err());
        assert!(check("sandbox_mirrors", json!({"docker.io": ["https://me:pw@mirror.local"]})).is_err());
    }
}
