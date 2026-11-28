//! Which coding agents there are, what they are called, and their settings
//! (`coding_agents/base.py`, `settings_helpers.py`).
//!
//! The agents themselves are Store gateway plugins. What the plugin host knows of them
//! comes in as a [`Registry`]: the `llm_coding_agents` contribution rows and each agent's
//! `register_coding_agent` entry. Probing a CLI (`adapter.detect`) runs in its plugin;
//! [`Detect`] keeps the last answers so the picker never waits on a probe.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use crate::store::pyjson::{pystr, repr, truthy};

/// How long a probe's answers stand.
pub const DETECT_TTL_S: f64 = 600.0;
/// A start serves the last start's answers and probes again this long after.
pub const DETECT_BOOT_RECHECK_S: f64 = 60.0;

/// One `register_coding_agent` entry, as the plugin host reports it.
#[derive(Clone, Debug, Default, serde::Deserialize)]
#[serde(default)]
pub struct Registration {
    pub aliases: Vec<Value>,
    pub settings_defaults: Map<String, Value>,
    pub install_help: String,
    pub plugin_id: String,
    pub shows_thinking_effort: bool,
    pub can_login: bool,
    pub one_click_login: bool,
    pub can_logout: bool,
}

#[derive(Clone, Debug, Default, serde::Deserialize)]
#[serde(default)]
pub struct Registry {
    /// `get_contributions()["llm_coding_agents"]`.
    pub rows: Vec<Value>,
    /// By agent id; an agent missing here has no factory.
    pub registrations: BTreeMap<String, Registration>,
}

/// `id.strip().lower().replace("-", "_")`.
pub fn agent_key(value: &str) -> String {
    value.trim().to_lowercase().replace('-', "_")
}

impl Registry {
    fn row(&self, aid: &str) -> Option<&Map<String, Value>> {
        self.rows.iter().filter_map(Value::as_object).find(|row| agent_key(&pystr(row.get("id").unwrap_or(&Value::Null))) == aid && truthy(row.get("id").unwrap_or(&Value::Null)))
    }

    fn registered(&self, aid: &str) -> Option<&Registration> {
        self.registrations.get(aid)
    }

    /// `coding_agent_label`.
    pub fn label(&self, agent_id: &str) -> String {
        let aid = agent_key(agent_id);
        if aid == "ducky" {
            return "Ducky".into();
        }
        let label = self.row(&aid).and_then(|row| row.get("label")).filter(|v| truthy(v)).map(pystr).unwrap_or_default();
        if !label.trim().is_empty() {
            return label.trim().to_string();
        }
        if aid.is_empty() {
            "Agent".into()
        } else {
            title(&aid.replace('_', " "))
        }
    }

    /// `coding_agent_plugin_id` ("" for Ducky or one no plugin offers).
    pub fn plugin_id(&self, agent_id: &str) -> String {
        let aid = agent_key(agent_id);
        self.row(&aid).and_then(|row| row.get("plugin_id")).filter(|v| truthy(v)).map(|v| pystr(v).trim().to_lowercase()).unwrap_or_default()
    }

    /// `contributed_coding_agents`: offered by an enabled plugin and registered, in order.
    pub fn contributed(&self) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for row in self.rows.iter().filter_map(Value::as_object) {
            let aid = agent_key(&row.get("id").filter(|v| truthy(v)).map(pystr).unwrap_or_default());
            if aid.is_empty() || seen.contains(&aid) || self.registered(&aid).is_none() {
                continue;
            }
            seen.insert(aid.clone());
            out.push(aid);
        }
        out
    }

    /// `normalize_coding_agent`: the agent id a name or alias means; "ducky" for none.
    pub fn normalize(&self, value: Option<&str>) -> String {
        let raw = value.filter(|v| !v.is_empty()).unwrap_or("ducky");
        let mut key = raw.trim().to_lowercase().replace('-', "_").replace(' ', "_");
        if key == "embedded" || key == "default" {
            key = "ducky".into();
        }
        // One lookup in the alias table; a later agent's alias wins, as in Python's dict.
        let aliased = self.registrations.iter().filter(|(_, reg)| reg.aliases.iter().any(|alias| truthy(alias) && agent_key(&pystr(alias)) == key)).last();
        if let Some((aid, _)) = aliased {
            key = aid.clone();
        }
        if key == "ducky" || self.registered(&key).is_some() {
            return key;
        }
        "ducky".into()
    }
}

/// Python's `str.title()` for the ASCII ids agents have.
fn title(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut start = true;
    for ch in text.chars() {
        if ch.is_alphabetic() {
            out.extend(if start { ch.to_uppercase().collect::<Vec<_>>() } else { ch.to_lowercase().collect() });
            start = false;
        } else {
            out.push(ch);
            start = true;
        }
    }
    out
}

/// `normalize_coding_mode`.
pub fn normalize_mode(mode: &Value) -> Result<String, String> {
    match mode {
        Value::Null => Ok("agent".into()),
        Value::String(text) if text.is_empty() => Ok("agent".into()),
        Value::String(text) if matches!(text.trim().to_lowercase().as_str(), "ask" | "plan" | "agent") => Ok(text.trim().to_lowercase()),
        _ => Err(format!("Invalid coding-agent mode: {}; expected ask, plan or agent", repr(mode))),
    }
}

/// `which_cli`: the override when it is a file or on PATH (else ""), or `name` on PATH.
#[allow(clippy::disallowed_methods)] // on a blocking thread: callers use spawn_blocking
pub fn which_cli(name: &str, override_path: &str) -> String {
    let raw = override_path.trim();
    if !raw.is_empty() {
        let path = Path::new(raw);
        if path.is_file() {
            return std::fs::canonicalize(path).map(|p| plain(&p)).unwrap_or_else(|_| raw.to_string());
        }
        return which(raw).unwrap_or_default();
    }
    which(name).unwrap_or_default()
}

/// No `\\?\` in front, as Python's `resolve()` prints it.
fn plain(path: &Path) -> String {
    let text = path.to_string_lossy();
    text.strip_prefix(r"\\?\").unwrap_or(&text).to_string()
}

/// `shutil.which`: PATH, and PATHEXT on Windows.
#[allow(clippy::disallowed_methods)] // on a blocking thread
fn which(name: &str) -> Option<String> {
    let exts: Vec<String> = if cfg!(windows) {
        let pathext = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into());
        let exts: Vec<String> = pathext.split(';').filter(|e| !e.is_empty()).map(str::to_lowercase).collect();
        if exts.iter().any(|ext| name.to_lowercase().ends_with(ext.as_str())) {
            vec![String::new()]
        } else {
            exts
        }
    } else {
        vec![String::new()]
    };
    let found = |candidate: PathBuf| candidate.is_file().then(|| candidate.to_string_lossy().into_owned());
    if name.contains(['/', '\\']) {
        return exts.iter().find_map(|ext| found(PathBuf::from(format!("{name}{ext}"))));
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).find_map(|dir| exts.iter().find_map(|ext| found(dir.join(format!("{name}{ext}")))))
}

fn row_defaults() -> Map<String, Value> {
    json!({"enabled": true, "cli_path": "", "default_args": ""}).as_object().cloned().unwrap_or_default()
}

/// `_registered_defaults`: each offered agent's `settings_defaults`, with the three keys set.
fn registered_defaults(registry: &Registry) -> Vec<(String, Map<String, Value>)> {
    let mut out: Vec<(String, Map<String, Value>)> = Vec::new();
    for row in registry.rows.iter().filter_map(Value::as_object) {
        let aid = agent_key(&row.get("id").filter(|v| truthy(v)).map(pystr).unwrap_or_default());
        if aid.is_empty() {
            continue;
        }
        let mut defaults = registry.registered(&aid).map(|reg| reg.settings_defaults.clone()).unwrap_or_default();
        for (key, value) in row_defaults() {
            defaults.entry(key).or_insert(value);
        }
        match out.iter_mut().find(|(id, _)| *id == aid) {
            Some(slot) => slot.1 = defaults,
            None => out.push((aid, defaults)),
        }
    }
    out
}

/// `coding_agents_dict`: every offered agent's settings (and saved rows of ones whose plugin
/// is off now), defaults filled in.
pub fn coding_agents_dict(registry: &Registry, saved: &Value) -> Map<String, Value> {
    let raw = saved.as_object().cloned().unwrap_or_default();
    let mut defaults = registered_defaults(registry);
    for (key, entry) in &raw {
        let aid = agent_key(key);
        if !aid.is_empty() && entry.is_object() && !defaults.iter().any(|(id, _)| *id == aid) {
            defaults.push((aid, row_defaults()));
        }
    }
    let mut out = Map::new();
    for (key, base) in defaults {
        let entry = raw.get(&key).and_then(Value::as_object).cloned().unwrap_or_default();
        let mut merged = base.clone();
        for (field, value) in entry {
            if !value.is_null() {
                merged.insert(field, value);
            }
        }
        let enabled = merged.get("enabled").map_or(true, truthy);
        merged.insert("enabled".into(), json!(enabled));
        let cli_path = merged.get("cli_path").filter(|v| truthy(v)).map(pystr).unwrap_or_default();
        merged.insert("cli_path".into(), json!(cli_path));
        let args = merged.get("default_args").filter(|v| truthy(v)).or_else(|| base.get("default_args").filter(|v| truthy(v))).map(pystr).unwrap_or_default();
        merged.insert("default_args".into(), json!(args));
        out.insert(key, Value::Object(merged));
    }
    out
}

/// `coding_agent_cfg`.
pub fn coding_agent_cfg(registry: &Registry, saved: &Value, agent_id: &str) -> Value {
    coding_agents_dict(registry, saved).remove(&agent_key(agent_id)).unwrap_or_else(|| Value::Object(row_defaults()))
}

/// `patch_coding_agents`: a Settings edit on known agents' `enabled`, `cli_path`,
/// `default_args` and `permission_mode`.
pub fn patch_coding_agents(registry: &Registry, saved: &Value, patch: &Value) -> Map<String, Value> {
    let mut base = coding_agents_dict(registry, saved);
    let Some(patch) = patch.as_object() else { return base };
    let known: HashSet<String> = base.keys().cloned().chain(registered_defaults(registry).into_iter().map(|(id, _)| id)).collect();
    for (key, val) in patch {
        let aid = agent_key(key);
        let Some(val) = val.as_object().filter(|_| known.contains(&aid)) else { continue };
        let mut row = base.get(&aid).and_then(Value::as_object).cloned().unwrap_or_else(row_defaults);
        if let Some(enabled) = val.get("enabled") {
            row.insert("enabled".into(), json!(truthy(enabled)));
        }
        for field in ["cli_path", "default_args", "permission_mode"] {
            if let Some(value) = val.get(field) {
                row.insert(field.into(), json!(if truthy(value) { pystr(value) } else { String::new() }));
            }
        }
        base.insert(aid, Value::Object(row));
    }
    base
}

/// The built-in agent's `CodingAgentInfo.to_dict()`.
pub fn ducky_row() -> Value {
    json!({
        "id": "ducky", "label": "Ducky", "enabled": true, "available": true, "status": "Embedded agent",
        "cli_path": "", "default_args": "", "install_help": "", "shows_thinking_effort": false, "plugin_id": "",
        "logged_in": null, "can_login": false, "one_click_login": false, "can_logout": false, "sign_in_unavailable": "",
        "capabilities": {"terminal_agent": false, "chat_api": true, "a2a": true, "mcp_inject": false, "needs_api_key": false, "needs_cli": false, "supported_modes": ["agent"]},
        "models": [],
    })
}

/// `_instant_detect_payload`: Ducky plus a "Checking…" row per agent, no CLI started.
pub fn instant_detect_payload(registry: &Registry, saved: &Value) -> Value {
    let enabled: BTreeMap<String, bool> = saved.as_object().into_iter().flatten().filter_map(|(aid, cfg)| Some((agent_key(aid), truthy(cfg.as_object()?.get("enabled")?)))).collect();
    let mut agents = vec![ducky_row()];
    for aid in registry.contributed() {
        agents.push(json!({
            "id": aid, "label": registry.label(&aid), "enabled": enabled.get(&aid).copied().unwrap_or(true),
            "available": false, "status": "Checking…", "cli_path": "", "default_args": "", "install_help": "",
            "shows_thinking_effort": false, "plugin_id": registry.plugin_id(&aid), "capabilities": {}, "models": [],
        }));
    }
    json!({"agents": agents, "checking": true})
}

/// The detect answers' cache (`detect_all`, `invalidate_detect_cache`, `kick_detect_refresh`).
/// Times are monotonic seconds; the caller runs the probes when [`Detect::serve`] says so.
#[derive(Debug)]
pub struct Detect {
    cache: Option<Value>,
    at: f64,
    saved_read: bool,
    inflight: bool,
}

impl Default for Detect {
    fn default() -> Self {
        Detect { cache: None, at: f64::NEG_INFINITY, saved_read: false, inflight: false }
    }
}

impl Detect {
    /// Expire the answers; the last ones stay on show while a probe runs.
    pub fn invalidate(&mut self) {
        self.at = f64::NEG_INFINITY;
    }

    /// What the picker shows now, and whether a probe must start. `saved` is read on the
    /// first ask only: the last start's answers, probed again a minute later.
    pub fn serve(&mut self, now: f64, saved: impl FnOnce() -> Option<Value>, instant: impl FnOnce() -> Value) -> (Value, bool) {
        if !self.saved_read {
            self.saved_read = true;
            if let Some(saved) = saved().filter(|saved| saved["agents"].is_array()) {
                if self.cache.is_none() {
                    self.cache = Some(saved);
                    self.at = now - DETECT_TTL_S + DETECT_BOOT_RECHECK_S;
                }
            }
        }
        if let Some(cached) = &self.cache {
            if now - self.at < DETECT_TTL_S {
                return (cached.clone(), false);
            }
        }
        let start = self.begin();
        (self.cache.clone().unwrap_or_else(instant), start)
    }

    /// Claim the one probe run; false while one runs.
    pub fn begin(&mut self) -> bool {
        !std::mem::replace(&mut self.inflight, true)
    }

    /// One agent's row landed (or every row, at the end).
    pub fn publish(&mut self, agents: Vec<Value>, now: f64) {
        self.cache = Some(json!({"agents": agents}));
        self.at = now;
    }

    /// The probe run ended; what to save for the next start.
    pub fn finish(&mut self) -> Option<Value> {
        self.inflight = false;
        self.cache.clone()
    }
}

/// `<appdata>/coding_agents_detect.json`.
pub fn detect_saved_path(app_data: &Path) -> PathBuf {
    app_data.join("coding_agents_detect.json")
}

#[allow(clippy::disallowed_methods)] // on a blocking thread
pub fn read_saved_detect(app_data: &Path) -> Option<Value> {
    let data: Value = serde_json::from_slice(&std::fs::read(detect_saved_path(app_data)).ok()?).ok()?;
    data["agents"].is_array().then_some(data)
}

/// Saved whole or not at all; no saved answers only means the next start probes.
#[allow(clippy::disallowed_methods)] // on a blocking thread
pub fn save_detect(app_data: &Path, payload: &Value) {
    if !payload.is_object() {
        return;
    }
    let path = detect_saved_path(app_data);
    let tmp = path.with_file_name(format!("coding_agents_detect.json.{}.tmp", std::process::id()));
    let wrote = std::fs::create_dir_all(app_data).and_then(|()| std::fs::write(&tmp, crate::store::pyjson::dumps_ascii(payload))).and_then(|()| std::fs::rename(&tmp, &path));
    if wrote.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry() -> Registry {
        serde_json::from_value(json!({
            "rows": [{"id": "Claude-Code", "label": "Claude Code", "plugin_id": "Anthropic"}, {"id": "codex"}, {"id": "ghost"}],
            "registrations": {"claude_code": {"aliases": ["claude"], "settings_defaults": {"permission_mode": "auto"}}, "codex": {}},
        }))
        .unwrap()
    }

    #[test]
    fn names_and_aliases() {
        let reg = registry();
        assert_eq!(reg.normalize(Some("Claude")), "claude_code");
        assert_eq!(reg.normalize(Some("default")), "ducky");
        assert_eq!(reg.normalize(Some("ghost")), "ducky", "offered but not registered");
        assert_eq!(reg.normalize(None), "ducky");
        assert_eq!(reg.label("claude-code"), "Claude Code");
        assert_eq!(reg.label("open_code"), "Open Code");
        assert_eq!(reg.plugin_id("claude_code"), "anthropic");
        assert_eq!(reg.contributed(), ["claude_code", "codex"]);
        assert_eq!(normalize_mode(&json!(" Plan ")).unwrap(), "plan");
        assert_eq!(normalize_mode(&json!("x")).unwrap_err(), "Invalid coding-agent mode: 'x'; expected ask, plan or agent");
    }

    #[test]
    fn settings_merge_and_patch() {
        let reg = registry();
        let saved = json!({"codex": {"cli_path": null, "enabled": false}, "old_one": {"cli_path": "/x"}});
        let all = coding_agents_dict(&reg, &saved);
        assert_eq!(all["claude_code"]["permission_mode"], "auto");
        assert_eq!(all["codex"]["enabled"], false);
        assert_eq!(all["old_one"]["cli_path"], "/x");
        let patched = patch_coding_agents(&reg, &saved, &json!({"Codex": {"enabled": 1, "default_args": null}, "nobody": {"enabled": true}}));
        assert_eq!(patched["codex"]["enabled"], true);
        assert!(!patched.contains_key("nobody"));
    }

    #[test]
    fn the_cache_serves_old_answers_and_probes_once() {
        let mut detect = Detect::default();
        let saved = json!({"agents": [{"id": "ducky"}]});
        let (shown, probe) = detect.serve(1000.0, || Some(saved.clone()), || json!({}));
        assert_eq!((shown, probe), (saved.clone(), false), "a start shows the last start's answers");
        let (_, probe) = detect.serve(1000.0 + DETECT_BOOT_RECHECK_S + 1.0, || None, || json!({}));
        assert!(probe, "and probes a minute later");
        let (_, again) = detect.serve(1000.0 + DETECT_BOOT_RECHECK_S + 2.0, || None, || json!({}));
        assert!(!again, "one probe run at a time");
        detect.publish(vec![json!({"id": "ducky"}), json!({"id": "codex"})], 2000.0);
        assert!(detect.finish().is_some());
        detect.invalidate();
        assert!(detect.serve(2001.0, || None, || json!({})).1);
    }
}
