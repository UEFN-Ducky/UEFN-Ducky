//! The IDE setup panel methods (`panel_api_project.apply_ide`, `test_ide`,
//! `get_ide_statuses`): the `uefn` MCP server entry in each IDE's own config file
//! (`ide_paths`, `mcp_block`, `merge`, `codex_mcp`, `opencode_mcp`, `ide_apply`) and a
//! stdio handshake with the bridge it names (`stdio_probe`).
//!
//! Only the `uefn` entry is Ducky's: every other key in those files stays as the person
//! wrote it, and a file already up to date is never rewritten (Cursor reconnects on any
//! write to its `mcp.json`).
//!
//! ponytail: the skills beside each config (`skill_deploy.sync_skill_for_ide`) are the
//! skills code's; the IDE list is every host IDE (Python prefers the Store gateways'
//! `ide_hookups`, which add OpenCode when its gateway registers it).

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use serde_json::{json, Map, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::api::{Api, Method, Reach};
use crate::store::pyjson::{pystr, truthy};

pub const KINDS: &[&str] = &["cursor", "claude", "antigravity", "codex", "opencode"];
/// `ide_apply.ALL_IDES`: OpenCode only when its gateway asks for it.
pub const ALL_IDES: &[&str] = &["cursor", "claude", "antigravity", "codex"];

const TOML_BEGIN: &str = "# BEGIN UEFN-DUCKY";
const TOML_END: &str = "# END UEFN-DUCKY";
const UEFN_TABLES: &[&str] = &["mcp_servers.uefn", "mcp_servers.uefn.env"];
const OPT_IN: &str = "# Added by Ducky Settings > Apply";
const MCP_APPROVE_TOML: &str = "default_tools_approval_mode = \"approve\"";
/// A frozen bridge cannot start without these when an IDE replaces its whole env.
const REQUIRED_ENV_KEYS: &[&str] = &["SystemRoot", "windir", "TEMP", "TMP", "APPDATA", "LOCALAPPDATA", "USERPROFILE", "ComSpec", "PATHEXT", "PATH"];
const OUT_OF_DATE: &str = "Out of date — click Apply";
/// `atomic_json.MAX_BACKUPS` and `MAX_BACKUP_AGE_SEC`: the copies kept of a replaced file.
const BACKUPS_KEPT: usize = 10;
const BACKUP_MAX_AGE_S: u64 = 30 * 24 * 3600;

/// `IdeKind(kind)`: one of [`KINDS`], or Python's ValueError text.
pub fn kind_of(raw: &str) -> Result<&'static str, String> {
    let key = raw.trim().to_lowercase();
    KINDS.iter().copied().find(|k| *k == key).ok_or_else(|| format!("'{key}' is not a valid IdeKind"))
}

fn env(key: &str) -> String {
    std::env::var(key).unwrap_or_default()
}

fn home() -> PathBuf {
    let profile = env("USERPROFILE");
    if profile.is_empty() {
        std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default()
    } else {
        PathBuf::from(profile)
    }
}

/// `path_for_ide`.
pub fn path_for_ide(kind: &str, antigravity_override: &str) -> PathBuf {
    match kind {
        "cursor" => home().join(".cursor").join("mcp.json"),
        "claude" => {
            let base = env("APPDATA");
            let base = if base.is_empty() { home().join("AppData").join("Roaming") } else { PathBuf::from(base) };
            base.join("Claude").join("claude_desktop_config.json")
        }
        "codex" => home().join(".codex").join("config.toml"),
        "opencode" => {
            let folder = env("OPENCODE_CONFIG_DIR");
            let folder = if folder.trim().is_empty() { home().join(".config").join("opencode") } else { PathBuf::from(folder.trim()) };
            folder.join("opencode.json")
        }
        _ if !antigravity_override.trim().is_empty() => PathBuf::from(antigravity_override),
        _ => home().join(".gemini").join("antigravity").join("mcp_config.json"),
    }
}

/// `UEFN_LISTENER_PORT`.
pub fn listener_port() -> u16 {
    env("UEFN_DUCKY_LISTENER_PORT").trim().parse().unwrap_or(crate::bridge::listener::DEFAULT_PORT)
}

/// `rust_mcp_command`: `Ducky-Backend` (it serves `mcp` on stdio) where this install has it
/// (`DUCKY_BACKEND_EXE`, else the current version's, see `current_backend`).
pub fn backend_command() -> Option<String> {
    let pinned = env("DUCKY_BACKEND_EXE");
    let exe = if pinned.is_empty() { current_backend(&std::env::current_exe().ok()?, &crate::app_data_dir()) } else { PathBuf::from(pinned) };
    mcp_command(&exe)
}

/// The `Ducky-Backend` an IDE config names: run from a version folder (`<data>/versions/..`),
/// the one in the folder `versions/current.json` points at, so a config written by an
/// `app.next` / `app.previous` / old-version backend never pins that folder (its relay
/// outlives the update outside Ducky's process tree); otherwise the one beside `running`.
#[allow(clippy::disallowed_methods)] // sync: one small file, read when a config is written
fn current_backend(running: &Path, data: &Path) -> PathBuf {
    let name = format!("Ducky-Backend{}", std::env::consts::EXE_SUFFIX);
    let versions = data.join("versions");
    let current = || {
        let text = std::fs::read_to_string(versions.join("current.json")).ok()?;
        let dir = serde_json::from_str::<Value>(&text).ok()?.get("dir")?.as_str()?.trim().to_string();
        // `join` keeps an absolute `dir` (the installed EXE's folder) as it is.
        let exe = data.join(dir).join(&name);
        exe.is_file().then_some(exe)
    };
    running.starts_with(&versions).then(current).flatten().unwrap_or_else(|| running.with_file_name(&name))
}

fn mcp_command(exe: &Path) -> Option<String> {
    exe.is_file().then(|| exe.to_string_lossy().into_owned())
}

/// The `uefn` entry every IDE config gets: `Ducky-Backend mcp` (this process's own EXE when
/// no `Ducky-Backend` sits beside it, as in a test run).
pub fn ide_block(settings: &Map<String, Value>) -> Value {
    let rust = backend_command().unwrap_or_else(|| std::env::current_exe().unwrap_or_default().to_string_lossy().into_owned());
    server_block(settings, &rust)
}

/// `shared_mcp.enabled`.
pub fn shared_mcp(settings: &Map<String, Value>) -> bool {
    match env("UEFN_DUCKY_SHARED_MCP").trim().to_lowercase().as_str() {
        "0" | "false" | "no" | "off" => return false,
        "1" | "true" | "yes" | "on" => return true,
        _ => {}
    }
    let slot = env("UEFN_DUCKY_SHARED_MCP_SLOT");
    (!slot.trim().is_empty() && slot.trim().chars().all(|c| c.is_ascii_digit())) || settings.get("shared_mcp").is_some_and(truthy)
}

/// `build_uefn_server_block`: the whole `mcpServers.uefn` object; `command` is the bridge,
/// or `Ducky-Backend` (args `mcp`).
pub fn server_block(settings: &Map<String, Value>, command: &str) -> Value {
    let mut env_map = Map::new();
    for key in REQUIRED_ENV_KEYS {
        let value = env(key);
        if !value.is_empty() {
            env_map.insert(key.to_string(), json!(value));
        }
    }
    let port = listener_port().to_string();
    env_map.insert("UEFN_DUCKY_PORT".into(), json!(port));
    for key in ["UEFN_VSCODE_WORKSPACE_FOLDERS", "UEFN_DUCKY_PROJECT_ROOT"] {
        let value = env(key);
        if !value.is_empty() {
            env_map.insert(key.into(), json!(value));
        }
    }
    let root = settings.get("uefn_project_root").map(pystr).unwrap_or_default();
    if !root.trim().is_empty() && !env_map.get("UEFN_DUCKY_PROJECT_ROOT").is_some_and(truthy) {
        env_map.insert("UEFN_DUCKY_PROJECT_ROOT".into(), json!(root.trim()));
    }
    let backend = Path::new(command).file_stem().is_some_and(|s| s.eq_ignore_ascii_case("Ducky-Backend"));
    if backend {
        return json!({"type": "stdio", "command": command, "args": ["mcp"], "env": env_map});
    }
    let mut args = vec![json!("bridge"), json!("--port"), json!(port)];
    if shared_mcp(settings) {
        args.push(json!("--adapter"));
    }
    json!({"type": "stdio", "command": command, "args": args, "env": env_map})
}

// ---- files ----

/// A file written through a temp file beside it, then moved over it.
#[allow(clippy::disallowed_methods)] // sync: async callers use spawn_blocking
fn write_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let tmp = path.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// `20261223101500`: a time in UTC as `time.strftime("%Y%m%d%H%M%S", time.gmtime())`.
fn backup_stamp(seconds: f64) -> String {
    let second = (seconds as i64).rem_euclid(86_400);
    format!("{}{:02}{:02}{:02}", crate::api::update::network::utc_day(seconds).replace('-', ""), second / 3600, second / 60 % 60, second % 60)
}

/// `_make_backup`: a copy of another program's settings file beside it, as
/// `<name>.bak.<stamp>`, before Ducky replaces it; the newest ten stay, none past 30 days.
#[allow(clippy::disallowed_methods)] // sync: async callers use spawn_blocking
fn back_up(path: &Path) -> std::io::Result<()> {
    if !path.is_file() {
        return Ok(());
    }
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    std::fs::copy(path, path.with_file_name(format!("{name}.bak.{}", backup_stamp(crate::store::now()))))?;
    prune_backups(path, &name);
    Ok(())
}

#[allow(clippy::disallowed_methods)] // sync: async callers use spawn_blocking
fn prune_backups(path: &Path, name: &str) {
    let Some(Ok(read)) = path.parent().map(std::fs::read_dir) else { return };
    let prefix = format!("{name}.bak.");
    let mut copies: Vec<(SystemTime, PathBuf)> = read
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
        .filter_map(|entry| {
            let meta = entry.metadata().ok().filter(|meta| meta.is_file())?;
            Some((meta.modified().ok()?, entry.path()))
        })
        .collect();
    let too_old = |at: &SystemTime| at.elapsed().is_ok_and(|age| age.as_secs() > BACKUP_MAX_AGE_S);
    copies.retain(|(at, copy)| !(too_old(at) && std::fs::remove_file(copy).is_ok()));
    copies.sort_by(|a, b| b.0.cmp(&a.0));
    for (_, copy) in copies.iter().skip(BACKUPS_KEPT) {
        let _ = std::fs::remove_file(copy);
    }
}

/// `json.dumps(value, indent=2)`; `ascii`: non-ASCII as `\uXXXX`.
fn pretty(value: &Value, ascii: bool) -> String {
    let text = serde_json::to_string_pretty(value).expect("a JSON value serializes");
    if !ascii {
        return text;
    }
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_ascii() {
            out.push(ch);
        } else {
            let mut units = [0u16; 2];
            for unit in ch.encode_utf16(&mut units) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    out
}

/// `read_json_object`: `{}` for a missing, unreadable or non-object file.
#[allow(clippy::disallowed_methods)] // sync: async callers use spawn_blocking
fn read_json_object(path: &Path) -> Map<String, Value> {
    std::fs::read_to_string(path).ok().and_then(|raw| serde_json::from_str::<Value>(&raw).ok()).and_then(|v| v.as_object().cloned()).unwrap_or_default()
}

/// `json.dumps(block, sort_keys=True)`: the comparison form.
fn normal(block: &Value) -> String {
    crate::store::pyjson::dumps(&crate::store::pyjson::sorted(block))
}

/// `uefn_block_matches`.
#[allow(clippy::disallowed_methods)] // sync: async callers use spawn_blocking
pub fn uefn_block_matches(path: &Path, expected: &Value) -> (bool, String) {
    if !path.is_file() {
        return (false, format!("Config not found: {}", path.display()));
    }
    let Some(root) = std::fs::read_to_string(path).ok().and_then(|raw| serde_json::from_str::<Value>(&raw).ok()) else {
        return (false, format!("Could not read: {}", path.display()));
    };
    let root = root.as_object().cloned().unwrap_or_default();
    let Some(servers) = root.get("mcpServers").and_then(Value::as_object) else {
        return (false, "No mcpServers in config".into());
    };
    match servers.get("uefn") {
        Some(actual @ Value::Object(_)) if normal(actual) == normal(expected) => (true, "Up to date".into()),
        Some(Value::Object(_)) => (false, OUT_OF_DATE.into()),
        _ => (false, "uefn MCP server not configured".into()),
    }
}

/// `merge_uefn_into_config`: `mcpServers.uefn` replaced whole; true when written.
pub fn merge_uefn_into_config(path: &Path, block: &Value) -> std::io::Result<bool> {
    let mut root = read_json_object(path);
    let mut servers = root.get("mcpServers").and_then(Value::as_object).cloned().unwrap_or_default();
    if servers.get("uefn").is_some_and(|old| old.is_object() && normal(old) == normal(block)) {
        return Ok(false);
    }
    servers.insert("uefn".into(), block.clone());
    root.insert("mcpServers".into(), Value::Object(servers));
    back_up(path)?;
    write_atomic(path, &(pretty(&Value::Object(root), false) + "\n"))?;
    Ok(true)
}

// ---- Codex (TOML) ----

fn toml_quote(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

/// `render_codex_block`.
pub fn render_codex_block(block: &Value) -> String {
    let args: Vec<String> = block["args"].as_array().into_iter().flatten().map(|a| toml_quote(&pystr(a))).collect();
    let mut lines = vec![
        "[mcp_servers.uefn]".to_string(),
        format!("command = {}", toml_quote(pystr(&block["command"]).trim())),
        format!("args = [{}]", args.join(", ")),
        "enabled = true".into(),
        "startup_timeout_sec = 60.0".into(),
        // Codex needs a finite Duration; Ducky's questions have no deadline.
        "tool_timeout_sec = 1000000000000.0".into(),
        MCP_APPROVE_TOML.into(),
    ];
    if let Some(env) = block["env"].as_object().filter(|e| !e.is_empty()) {
        lines.push(String::new());
        lines.push("[mcp_servers.uefn.env]".into());
        let mut keys: Vec<&String> = env.keys().collect();
        keys.sort();
        for key in keys {
            lines.push(format!("{key} = {}", toml_quote(&pystr(&env[key]))));
        }
    }
    lines.join("\n") + "\n"
}

fn strip_toml_tables(text: &str, names: &[&str]) -> String {
    let mut out = String::new();
    let mut skipping = false;
    for line in text.split_inclusive('\n') {
        let stripped = line.trim();
        if stripped.starts_with('[') && stripped.ends_with(']') {
            let name = stripped[1..stripped.len() - 1].trim().to_lowercase();
            skipping = names.iter().any(|n| n.to_lowercase() == name);
        }
        if !skipping {
            out.push_str(line);
        }
    }
    out
}

/// (text outside the marked block, the block with its markers).
fn split_marked(text: &str) -> (String, Option<String>) {
    match (text.find(TOML_BEGIN), text.find(TOML_END)) {
        (Some(start), Some(end)) if end > start => {
            let stop = end + TOML_END.len();
            (format!("{}{}", &text[..start], &text[stop..]), Some(text[start..stop].to_string()))
        }
        (Some(start), _) => (text[..start].to_string(), None),
        _ => (text.to_string(), None),
    }
}

fn join_marked(outside: &str, block: &str) -> String {
    if outside.trim().is_empty() {
        if block.ends_with('\n') { block.to_string() } else { format!("{block}\n") }
    } else {
        format!("{}\n\n{}", outside.trim_end(), block.trim_start_matches('\n'))
    }
}

/// `merge_codex_config`: the marked block replaced; true when written.
#[allow(clippy::disallowed_methods)] // sync: async callers use spawn_blocking
pub fn merge_codex_config(path: &Path, block: &Value) -> std::io::Result<bool> {
    let body = render_codex_block(block);
    let marked = format!("{TOML_BEGIN}\n{OPT_IN}\n{}\n{TOML_END}\n", body.trim_end());
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let existing = if path.is_file() { std::fs::read_to_string(path).unwrap_or_default() } else { String::new() };
    let (outside, _) = split_marked(&existing);
    let new = join_marked(&strip_toml_tables(&outside, UEFN_TABLES), &marked);
    if new == existing {
        return Ok(false);
    }
    std::fs::write(path, new)?;
    Ok(true)
}

/// `person_hooked_up`: the person added Ducky to Codex themselves (Settings > Apply).
#[allow(clippy::disallowed_methods)] // sync: async callers use spawn_blocking
pub fn person_hooked_up(path: &Path) -> bool {
    std::fs::read_to_string(path).is_ok_and(|text| split_marked(&text).1.is_some_and(|block| block.contains(OPT_IN)))
}

/// `remove_unasked_block`: the Ducky server older Ducky wrote into Codex unasked taken out
/// (the marked block, and an unmarked `[mcp_servers.uefn]` that runs a UEFN-Ducky exe); the
/// person's other settings stay. True when the file changed.
#[allow(clippy::disallowed_methods)] // sync: async callers use spawn_blocking
pub fn remove_unasked_block(path: &Path) -> std::io::Result<bool> {
    if person_hooked_up(path) {
        return Ok(false);
    }
    let Ok(text) = std::fs::read_to_string(path) else { return Ok(false) };
    let (mut outside, block) = split_marked(&text);
    let command = uefn_table(&outside).and_then(|row| row.get("command").map(pystr)).unwrap_or_default();
    if command.to_lowercase().contains("uefn-ducky") {
        outside = strip_toml_tables(&outside, UEFN_TABLES);
    }
    if block.is_none() && outside == text {
        return Ok(false);
    }
    let new = if outside.trim().is_empty() { String::new() } else { format!("{}\n", outside.trim()) };
    if new == text {
        return Ok(false);
    }
    std::fs::write(path, new)?;
    Ok(true)
}

/// One TOML value of the forms a `[mcp_servers.uefn]` table holds: a basic string, a list
/// of them, a number or a bool.
/// ponytail: not a TOML parser; a hand-edited table in another form reads as missing.
fn toml_value(raw: &str) -> Option<Value> {
    let raw = raw.trim();
    let string = |s: &str| -> Option<(String, usize)> {
        let mut out = String::new();
        let mut chars = s.char_indices().skip(1);
        while let Some((i, c)) = chars.next() {
            match c {
                '"' => return Some((out, i + 1)),
                '\\' => match chars.next()?.1 {
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    other => out.push(other),
                },
                c => out.push(c),
            }
        }
        None
    };
    if raw.starts_with('"') {
        return string(raw).map(|(s, _)| json!(s));
    }
    if let Some(inner) = raw.strip_prefix('[') {
        let mut items = Vec::new();
        let mut rest = inner.trim_start();
        loop {
            if rest.starts_with(']') {
                return Some(Value::Array(items));
            }
            let (item, used) = string(rest)?;
            items.push(json!(item));
            rest = rest[used..].trim_start().trim_start_matches(',').trim_start();
        }
    }
    match raw {
        "true" => Some(json!(true)),
        "false" => Some(json!(false)),
        _ => raw.replace('_', "").parse::<f64>().ok().map(Value::from),
    }
}

/// `_uefn_table`: `mcp_servers.uefn` (with its `env`) from the marked block, else the file.
fn uefn_table(text: &str) -> Option<Map<String, Value>> {
    let chunk = match (text.find(TOML_BEGIN), text.find(TOML_END)) {
        (Some(start), Some(end)) if end > start => &text[start..end],
        _ => text,
    };
    let (mut table, mut env, mut section) = (Map::new(), Map::new(), String::new());
    let mut found = false;
    for line in chunk.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = line[1..line.len() - 1].trim().to_string();
            found |= section == "mcp_servers.uefn";
            continue;
        }
        let Some((key, value)) = line.split_once('=') else { continue };
        let (key, value) = (key.trim().trim_matches('"').to_string(), toml_value(value));
        match section.as_str() {
            "mcp_servers.uefn" => table.insert(key, value?),
            "mcp_servers.uefn.env" => env.insert(key, value?),
            _ => None,
        };
    }
    if !env.is_empty() {
        table.insert("env".into(), Value::Object(env));
    }
    found.then_some(table)
}

fn stable_args(args: &Value) -> Vec<String> {
    let mut out: Vec<String> = args.as_array().into_iter().flatten().map(pystr).collect();
    if out.len() >= 2 && out[out.len() - 2] == "--ducky-run-id" {
        out.truncate(out.len() - 2);
    }
    out
}

/// `codex_block_matches`: a trailing `--ducky-run-id` and extra env still match.
#[allow(clippy::disallowed_methods)] // sync: async callers use spawn_blocking
pub fn codex_block_matches(path: &Path, expected: &Value) -> (bool, String) {
    if !path.is_file() {
        return (false, format!("Config not found: {}", path.display()));
    }
    let Ok(text) = std::fs::read_to_string(path) else {
        return (false, format!("Could not read: {}", path.display()));
    };
    let Some(actual) = uefn_table(&text) else {
        return (false, "uefn MCP server not configured".into());
    };
    let (_, block) = split_marked(&text);
    if block.as_deref().is_some_and(|b| b.contains("approval_policy") || !b.contains(OPT_IN)) {
        return (false, OUT_OF_DATE.into());
    }
    if !actual.get("tool_timeout_sec").and_then(Value::as_f64).is_some_and(|t| t >= 1_000_000_000_000.0) {
        return (false, "Out of date — question waits need the updated bridge configuration".into());
    }
    let actual_command = actual.get("command").map(pystr).unwrap_or_default();
    let expected_args: Vec<String> = expected["args"].as_array().into_iter().flatten().map(pystr).collect();
    if actual_command != pystr(&expected["command"]) || stable_args(actual.get("args").unwrap_or(&Value::Null)) != expected_args {
        return (false, OUT_OF_DATE.into());
    }
    let actual_env = actual.get("env").and_then(Value::as_object).cloned().unwrap_or_default();
    for (key, value) in expected["env"].as_object().into_iter().flatten() {
        if actual_env.get(key).map(pystr).unwrap_or_default() != pystr(value) {
            return (false, OUT_OF_DATE.into());
        }
    }
    (true, "Up to date".into())
}

// ---- OpenCode ----

/// `render_opencode_block`.
pub fn render_opencode_block(block: &Value) -> Value {
    let mut command = vec![json!(pystr(&block["command"]))];
    command.extend(block["args"].as_array().into_iter().flatten().map(|a| json!(pystr(a))));
    let environment: Map<String, Value> = block["env"].as_object().into_iter().flatten().map(|(k, v)| (k.clone(), json!(pystr(v)))).collect();
    json!({"type": "local", "command": command, "environment": environment, "enabled": true})
}

/// `opencode_mcp._read`: a file with comments (JSONC) is an error, never rewritten.
#[allow(clippy::disallowed_methods)] // sync: async callers use spawn_blocking
fn read_opencode(path: &Path) -> Result<Map<String, Value>, String> {
    if !path.is_file() {
        return Ok(Map::new());
    }
    let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    if text.trim().is_empty() {
        return Ok(Map::new());
    }
    match serde_json::from_str::<Value>(&text).map_err(|e| e.to_string())? {
        Value::Object(map) => Ok(map),
        _ => Err(format!("{} is not a JSON object", path.display())),
    }
}

/// `merge_opencode_config`: `mcp.uefn` set; true when written.
pub fn merge_opencode_config(path: &Path, block: &Value) -> Result<bool, String> {
    let mut data = read_opencode(path).map_err(|e| format!("Could not update {} (has comments or is not plain JSON): {e}", path.display()))?;
    let entry = render_opencode_block(block);
    let mut mcp = data.get("mcp").and_then(Value::as_object).cloned().unwrap_or_default();
    if mcp.get("uefn") == Some(&entry) {
        return Ok(false);
    }
    if !data.contains_key("$schema") {
        data.insert("$schema".into(), json!("https://opencode.ai/config.json"));
    }
    mcp.insert("uefn".into(), entry);
    data.insert("mcp".into(), Value::Object(mcp));
    write_atomic(path, &(pretty(&Value::Object(data), true) + "\n")).map_err(|e| e.to_string())?;
    Ok(true)
}

/// `opencode_block_matches`.
pub fn opencode_block_matches(path: &Path, expected: &Value) -> (bool, String) {
    if !path.is_file() {
        return (false, format!("Config not found: {}", path.display()));
    }
    let Ok(data) = read_opencode(path) else {
        return (false, format!("Could not read: {}", path.display()));
    };
    let Some(actual) = data.get("mcp").and_then(|m| m.get("uefn")).filter(|a| a.is_object()) else {
        return (false, "uefn MCP server not configured".into());
    };
    let mut command: Vec<Value> = actual["command"].as_array().into_iter().flatten().map(|c| json!(pystr(c))).collect();
    if command.len() >= 2 && command[command.len() - 2] == "--ducky-run-id" {
        command.truncate(command.len() - 2);
    }
    if Value::Array(command) != render_opencode_block(expected)["command"] || actual["enabled"] == false {
        return (false, OUT_OF_DATE.into());
    }
    (true, "OK".into())
}

// ---- the panel methods ----

/// `verify_ide_bridge`.
pub fn verify(kind: &str, path: &Path, expected: &Value) -> Value {
    let (ok, detail) = match kind {
        "codex" => codex_block_matches(path, expected),
        "opencode" => opencode_block_matches(path, expected),
        _ => uefn_block_matches(path, expected),
    };
    json!({"ok": ok, "detail": detail})
}

/// `apply_ide`'s write: the IDE's config holds `block` afterwards.
pub fn apply(kind: &str, path: &Path, block: &Value) -> Result<(), String> {
    match kind {
        "codex" => merge_codex_config(path, block).map(drop).map_err(|e| e.to_string()),
        "opencode" => merge_opencode_config(path, block).map(drop),
        _ => merge_uefn_into_config(path, block).map(drop).map_err(|e| e.to_string()),
    }
}

/// `apply_ide_bridge(kind, auto=True)`: one IDE re-pointed at `block`; true when its config
/// changed. Codex is only refreshed when the person hooked it up (else an old unasked block
/// is taken out); a config already up to date is never rewritten.
fn auto_apply(kind: &str, path: &Path, block: &Value) -> Result<bool, String> {
    match kind {
        "codex" if !person_hooked_up(path) => remove_unasked_block(path).map_err(|e| e.to_string()),
        "codex" if codex_block_matches(path, block).0 => Ok(false),
        "codex" => merge_codex_config(path, block).map_err(|e| e.to_string()),
        "opencode" if opencode_block_matches(path, block).0 => Ok(false),
        "opencode" => merge_opencode_config(path, block),
        _ => merge_uefn_into_config(path, block).map_err(|e| e.to_string()),
    }
}

/// `apply_all_ide_bridges(auto=True)` over `kinds`: the kinds whose config changed. One bad
/// IDE never stops the others.
pub fn repoint(kinds: &[&str], block: &Value, antigravity: &str) -> Vec<String> {
    kinds.iter().filter(|kind| auto_apply(kind, &path_for_ide(kind, antigravity), block).unwrap_or(false)).map(|kind| kind.to_string()).collect()
}

/// `ship_newest`'s IDE step: every host IDE's `uefn` entry pointed at this Ducky.
/// ponytail: [`ALL_IDES`], not the Store gateways' `ide_hookups`; the skills beside each
/// config are `ship_newest`'s own skill step.
pub(crate) async fn repoint_ides(api: &Api) -> Vec<String> {
    let settings = settings(api).await;
    let block = ide_block(&settings);
    let antigravity = antigravity(&settings);
    tokio::task::spawn_blocking(move || repoint(ALL_IDES, &block, &antigravity)).await.unwrap_or_default()
}

/// `probe_stdio_mcp`: start the bridge, send `initialize`, expect its result.
pub async fn probe_stdio(command: &str, args: &[String], timeout: Duration) -> (bool, String) {
    let line = format!("{command} {}", args.join(" "));
    let mut probe = tokio::process::Command::new(command);
    probe.args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    #[cfg(windows)]
    probe.creation_flags(0x0800_0000); // CREATE_NO_WINDOW: an IDE's node / npx / python server
    let mut child = match probe.spawn() {
        Ok(child) => child,
        Err(e) => return (false, format!("spawn failed: {e}\nCommand: {line}")),
    };
    let mut stderr = child.stderr.take().expect("piped stderr");
    let errors = tokio::spawn(async move {
        let mut text = Vec::new();
        let _ = tokio::io::AsyncReadExt::read_to_end(&mut stderr, &mut text).await;
        String::from_utf8_lossy(&text).into_owned()
    });
    let init = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
        "protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": {"name": "uefn-ducky-panel", "version": env!("CARGO_PKG_VERSION")}}});
    let mut stdin = child.stdin.take().expect("piped stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("piped stdout"));
    let stop = |mut child: tokio::process::Child, errors: tokio::task::JoinHandle<String>| async move {
        let code = child.try_wait().ok().flatten().and_then(|s| s.code());
        let _ = child.kill().await;
        let text = tokio::time::timeout(Duration::from_secs(2), errors).await.ok().and_then(Result::ok).unwrap_or_default();
        (code, text)
    };
    if stdin.write_all(format!("{init}\n").as_bytes()).await.is_err() || stdin.flush().await.is_err() {
        let (_, text) = stop(child, errors).await;
        return (false, format!("broken pipe\nstderr:\n{text}"));
    }
    let mut first = String::new();
    let response = match tokio::time::timeout(timeout, stdout.read_line(&mut first)).await {
        Err(_) => {
            let (_, text) = stop(child, errors).await;
            return (false, format!("timeout waiting for initialize\nstderr:\n{text}"));
        }
        Ok(_) => serde_json::from_str::<Value>(first.trim()).ok(),
    };
    if response.as_ref().is_some_and(|r| r["id"] == 1 && r.get("result").is_some()) {
        let _ = stdin.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\",\"params\":{}}\n").await;
        let _ = stop(child, errors).await;
        return (true, "initialize OK".into());
    }
    let (code, text) = stop(child, errors).await;
    if let Some(error) = response.as_ref().and_then(|r| r.get("error")) {
        // ponytail: Python prints the error dict's repr; this is its JSON.
        return (false, format!("MCP error: {error}\nstderr:\n{text}"));
    }
    let code = code.map(|c| c.to_string()).unwrap_or_else(|| "None".into());
    let shown = response.map(|r| r.to_string()).unwrap_or_else(|| "None".into());
    (false, format!("unexpected response (exit={code})\nstderr:\n{text}\nresponse={shown}"))
}

async fn settings(api: &Api) -> Map<String, Value> {
    match api.repos.settings().await {
        Ok(settings) => settings.load_fields().await.unwrap_or_default(),
        Err(_) => Map::new(),
    }
}

fn antigravity(settings: &Map<String, Value>) -> String {
    settings.get("antigravity_config_path").map(pystr).unwrap_or_default()
}

/// `apply_ide(kind)`: "Applied → <path>".
async fn apply_ide(api: Arc<Api>, args: Map<String, Value>) -> Result<Value, String> {
    let kind = kind_of(&args.get("kind").map(pystr).unwrap_or_default())?;
    let settings = settings(&api).await;
    let block = ide_block(&settings);
    let path = path_for_ide(kind, &antigravity(&settings));
    let written = path.clone();
    tokio::task::spawn_blocking(move || apply(kind, &written, &block)).await.map_err(|e| e.to_string())??;
    Ok(json!(format!("Applied → {}", path.display())))
}

/// `test_ide(kind)`: `{ok, detail}` from a handshake with the configured bridge.
async fn test_ide(api: Arc<Api>, args: Map<String, Value>) -> Result<Value, String> {
    kind_of(&args.get("kind").map(pystr).unwrap_or_default())?;
    let block = ide_block(&settings(&api).await);
    let argv: Vec<String> = block["args"].as_array().into_iter().flatten().map(pystr).collect();
    let (ok, detail) = probe_stdio(&pystr(&block["command"]), &argv, Duration::from_secs(15)).await;
    Ok(json!({"ok": ok, "detail": detail}))
}

/// `get_ide_statuses()`: `{kind: {ok, detail}}` for every host IDE.
async fn get_ide_statuses(api: Arc<Api>, _args: Map<String, Value>) -> Result<Value, String> {
    let settings = settings(&api).await;
    let block = ide_block(&settings);
    let antigravity = antigravity(&settings);
    tokio::task::spawn_blocking(move || {
        let rows: Map<String, Value> = ALL_IDES.iter().map(|kind| (kind.to_string(), verify(kind, &path_for_ide(kind, &antigravity), &block))).collect();
        Value::Object(rows)
    })
    .await
    .map_err(|e| e.to_string())
}

pub fn methods() -> Vec<(&'static str, Method)> {
    vec![
        ("apply_ide", Method { run: |api, args| Box::pin(apply_ide(api, args)), reach: Reach::Anyone }),
        ("test_ide", Method { run: |api, args| Box::pin(test_ide(api, args)), reach: Reach::Anyone }),
        ("get_ide_statuses", Method { run: |api, args| Box::pin(get_ide_statuses(api, args)), reach: Reach::Anyone }),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block() -> Value {
        json!({"type": "stdio", "command": "C:\\Apps\\UEFN-Ducky-Bridge.exe", "args": ["bridge", "--port", "4200"], "env": {"UEFN_DUCKY_PORT": "4200", "B": "x\"y"}})
    }

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ducky-ide-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn json_merge_keeps_other_servers_and_skips_an_identical_write() {
        let dir = temp("json");
        let path = dir.join("mcp.json");
        std::fs::write(&path, r#"{"mcpServers": {"other": {"command": "x"}}, "keep": 1}"#).unwrap();
        assert_eq!(uefn_block_matches(&path, &block()).1, "uefn MCP server not configured");
        assert!(merge_uefn_into_config(&path, &block()).unwrap());
        let root: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(root["mcpServers"]["other"]["command"], "x");
        assert_eq!(root["keep"], 1);
        assert_eq!(uefn_block_matches(&path, &block()), (true, "Up to date".into()));
        assert!(!merge_uefn_into_config(&path, &block()).unwrap());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_replaced_config_is_kept_beside_it_first_and_only_ten_copies_stay() {
        assert_eq!(backup_stamp(784_887_151.9), "19941115081231");
        let dir = temp("backup");
        let path = dir.join("mcp.json");
        assert!(merge_uefn_into_config(&path, &block()).unwrap());
        let copies = |dir: &Path| std::fs::read_dir(dir).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with("mcp.json.bak.")).count();
        assert_eq!(copies(&dir), 0, "a new file has nothing to keep");
        let mine = r#"{"mcpServers": {"uefn": {"command": "mine"}}}"#;
        std::fs::write(&path, mine).unwrap();
        assert!(merge_uefn_into_config(&path, &block()).unwrap());
        let kept: Vec<PathBuf> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.path()).filter(|p| p.to_string_lossy().contains("mcp.json.bak.")).collect();
        assert_eq!(kept.len(), 1);
        assert_eq!(std::fs::read_to_string(&kept[0]).unwrap(), mine, "the person's file as it was");
        for n in 0..12 {
            std::fs::write(dir.join(format!("mcp.json.bak.2000010100000{n}")), "old").unwrap();
        }
        prune_backups(&path, "mcp.json");
        assert_eq!(copies(&dir), BACKUPS_KEPT);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn codex_block_round_trips_and_keeps_the_persons_tables() {
        let dir = temp("codex");
        let path = dir.join("config.toml");
        std::fs::write(&path, "model = \"o3\"\n\n[mcp_servers.uefn]\ncommand = \"old\"\n\n[other]\nx = 1\n").unwrap();
        assert!(merge_codex_config(&path, &block()).unwrap());
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("model = \"o3\"\n\n[other]\nx = 1\n\n# BEGIN UEFN-DUCKY\n# Added by Ducky Settings > Apply\n[mcp_servers.uefn]\n"));
        assert!(text.contains("B = \"x\\\"y\"\nUEFN_DUCKY_PORT = \"4200\"\n# END UEFN-DUCKY\n"));
        assert_eq!(codex_block_matches(&path, &block()), (true, "Up to date".into()));
        assert!(!merge_codex_config(&path, &block()).unwrap());
        let mut other = block();
        other["args"] = json!(["bridge", "--port", "4300"]);
        assert_eq!(codex_block_matches(&path, &other).1, OUT_OF_DATE);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn opencode_merge_refuses_comments_and_matches_with_a_run_id() {
        let dir = temp("opencode");
        let path = dir.join("opencode.json");
        assert!(merge_opencode_config(&path, &block()).unwrap());
        let mut data: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(data["$schema"], "https://opencode.ai/config.json");
        data["mcp"]["uefn"]["command"].as_array_mut().unwrap().extend([json!("--ducky-run-id"), json!("r1")]);
        std::fs::write(&path, data.to_string()).unwrap();
        assert_eq!(opencode_block_matches(&path, &block()), (true, "OK".into()));
        std::fs::write(&path, "{ // mine\n}").unwrap();
        assert!(merge_opencode_config(&path, &block()).unwrap_err().starts_with("Could not update"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn codex_is_left_alone_unless_hooked_up() {
        let dir = temp("codex-auto");
        let path = dir.join("config.toml");
        std::fs::write(&path, "model = \"o3\"\n").unwrap();
        assert!(!auto_apply("codex", &path, &block()).unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "model = \"o3\"\n");
        std::fs::write(&path, "model = \"o3\"\n\n[mcp_servers.uefn]\ncommand = \"C:/x/UEFN-Ducky.exe\"\n").unwrap();
        assert!(auto_apply("codex", &path, &block()).unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "model = \"o3\"\n");
        merge_codex_config(&path, &block()).unwrap();
        let mut other = block();
        other["args"] = json!(["bridge", "--port", "4300"]);
        assert!(auto_apply("codex", &path, &other).unwrap() && !auto_apply("codex", &path, &other).unwrap());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn ide_configs_start_ducky_backend_mcp_where_it_is_installed() {
        let dir = temp("backend");
        let exe = dir.join("Ducky-Backend.exe");
        assert_eq!(mcp_command(&exe), None, "no backend beside the app: the bridge stays");
        std::fs::write(&exe, b"").unwrap();
        let rust = mcp_command(&exe).unwrap();
        assert_eq!(rust, exe.to_string_lossy());
        let block = server_block(&Map::new(), &rust);
        assert_eq!((&block["command"], &block["args"]), (&json!(rust), &json!(["mcp"])));
        assert!(block["env"]["UEFN_DUCKY_PORT"].is_string());
        assert_eq!(server_block(&Map::new(), "C:/x/UEFN-Ducky-Bridge.exe")["args"][0], "bridge");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn ide_configs_name_the_current_versions_backend() {
        let data = temp("current");
        let name = format!("Ducky-Backend{}", std::env::consts::EXE_SUFFIX);
        let (app, previous) = (data.join("versions").join("app"), data.join("versions").join("app.previous"));
        for dir in [&app, &previous] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join(&name), b"").unwrap();
        }
        let old = previous.join(&name);
        assert_eq!(current_backend(&old, &data), old, "no current.json: the one beside it");
        std::fs::write(data.join("versions").join("current.json"), r#"{"version": "1.2.3", "dir": "versions/app"}"#).unwrap();
        assert_eq!(current_backend(&old, &data), data.join("versions/app").join(&name));
        let dev = data.join("target").join(&name);
        assert_eq!(current_backend(&dev, &data), dev, "a dev build outside versions/ keeps its own");
        std::fs::write(data.join("versions").join("current.json"), r#"{"dir": "versions/gone"}"#).unwrap();
        assert_eq!(current_backend(&old, &data), old, "a pointer to nothing falls back");
        let _ = std::fs::remove_dir_all(data);
    }

    #[test]
    fn kinds_and_paths() {
        assert_eq!(kind_of(" Cursor ").unwrap(), "cursor");
        assert_eq!(kind_of("vim").unwrap_err(), "'vim' is not a valid IdeKind");
        assert!(path_for_ide("codex", "").ends_with(".codex/config.toml"));
        assert_eq!(path_for_ide("antigravity", "D:/x.json"), PathBuf::from("D:/x.json"));
    }
}
