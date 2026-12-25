//! The secrets and configs a file defines at its top, and a service's use of them.
//!
//! `environment` as a source is the secret saved in Ducky under that name, never a variable of
//! the PC: the checked copy names a variable nobody sets ([`SECRET_ENV`]), never a value.
//! Compose copies such a secret, and a config's `content`, into the container it made; with
//! Podman the file is not there afterwards, without an error (tried 2026-12-24 with a secret).
//! So whoever starts the stack writes each of [`given`] to a file and mounts it ([`mount`]).

use serde_json::Value;

use super::{default_name, guest, keys, object_or_none, project, Ctx};

const SECRET_DEF: &[&str] = &["name", "file", "environment"];
const CONFIG_DEF: &[&str] = &["name", "file", "environment", "content"];
const USE: &[&str] = &["source", "target", "uid", "gid", "mode"];
/// Text written into the Compose file itself.
const MAX_CONTENT: usize = 1 << 20;
/// Before a saved secret's name in the checked copy.
pub const SECRET_ENV: &str = "DUCKY_SECRET_";

const TOPS: [(&str, &str, &[&str]); 2] = [("secrets", "secret", SECRET_DEF), ("configs", "config", CONFIG_DEF)];

pub fn check(model: &mut Value, ctx: &Ctx, notes: &mut Vec<String>) -> Result<(), String> {
    let project = project(model);
    for (top, what, allowed) in TOPS {
        for (key, item) in model.get_mut(top).and_then(Value::as_object_mut).into_iter().flatten() {
            let at = format!("{top}.{key}.");
            object_or_none(Some(&*item), &at)?;
            if item.get("external").is_some_and(|e| e != false) {
                return Err(format!("external {what} not allowed: {key} (put it in a file of the project, or save it in Ducky and name it with `environment`)"));
            }
            keys(item, allowed, &at)?;
            default_name(item, &project, key, &at)?;
            if ["file", "environment", "content"].iter().filter(|source| item.get(**source).is_some_and(|v| !v.is_null())).count() > 1 {
                return Err(format!("{what} has more than one source: {key}"));
            }
            if let Some(file) = item.get("file").and_then(Value::as_str).map(str::to_string) {
                item["file"] = Value::String(guest(&file, ctx.root, what)?);
            }
            if item.get("content").and_then(Value::as_str).is_some_and(|text| text.len() > MAX_CONTENT) {
                return Err(format!("{what} text not allowed: {key} is over 1 MB"));
            }
            if let Some(variable) = item.get("environment").filter(|v| !v.is_null()) {
                let name = secret_name(variable.as_str().unwrap_or_default());
                if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                    return Err(format!("{what} name not allowed: {key} (letters, digits and _)"));
                }
                item["environment"] = Value::String(format!("{SECRET_ENV}{name}"));
            }
        }
    }
    uses(model, notes)
}

/// Each service's `secrets` and `configs`: long-form, and only what the file defines.
fn uses(model: &Value, notes: &mut Vec<String>) -> Result<(), String> {
    for (name, service) in model.get("services").and_then(Value::as_object).into_iter().flatten() {
        for (top, what, _) in TOPS {
            let list = match service.get(top) {
                None | Some(Value::Null) => continue,
                Some(Value::Array(list)) => list,
                Some(_) => return Err(format!("{top} must be long-form: a list")),
            };
            for used in list {
                if !used.is_object() {
                    return Err(format!("{top} must be long-form: a list"));
                }
                keys(used, USE, &format!("{top}."))?;
                let source = used.get("source").and_then(Value::as_str).unwrap_or_default();
                let Some(def) = model.get(top).and_then(|defs| defs.get(source)) else {
                    return Err(format!("{what} not defined: {source}"));
                };
                if used.get("target").is_some_and(|t| !t.is_string()) {
                    return Err(format!("{what} target not allowed: {source}"));
                }
                let number = |key: &str| match used.get(key) {
                    None | Some(Value::Null) => true,
                    Some(Value::Number(n)) => n.is_u64(),
                    Some(Value::String(s)) => !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()),
                    Some(_) => false,
                };
                if !["uid", "gid", "mode"].into_iter().all(number) {
                    return Err(format!("{what} owner or mode not allowed: {source} (numbers only)"));
                }
                // Compose mounts the file itself and says the same.
                if def.get("file").is_some() && ["uid", "gid", "mode"].iter().any(|key| used.get(*key).is_some_and(|v| !v.is_null())) {
                    notes.push(format!("{name}: uid, gid and mode of {source} not used, its file keeps its own"));
                }
            }
        }
    }
    Ok(())
}

/// The saved secret a source of `environment` means, in a file as written or in a checked copy.
pub fn secret_name(variable: &str) -> &str {
    variable.strip_prefix(SECRET_ENV).unwrap_or(variable)
}

/// What a file Ducky writes for a stack holds.
#[derive(Clone, Debug, PartialEq)]
pub enum Holds {
    /// The value of the secret saved under this name.
    Secret(String),
    /// This text.
    Text(String),
}

/// A secret or config of a checked copy that has no file yet.
#[derive(Clone, Debug, PartialEq)]
pub struct Given {
    /// `secrets` or `configs`.
    pub top: &'static str,
    pub key: String,
    pub holds: Holds,
}

/// The secrets and configs Ducky has to write to a file before the stack starts.
pub fn given(checked: &Value) -> Vec<Given> {
    let mut out = Vec::new();
    for (top, ..) in TOPS {
        for (key, def) in checked.get(top).and_then(Value::as_object).into_iter().flatten() {
            let holds = if let Some(variable) = def.get("environment").and_then(Value::as_str) {
                Holds::Secret(secret_name(variable).to_string())
            } else if let Some(text) = def.get("content").and_then(Value::as_str) {
                // The resolved model writes a plain `$` as `$$`, for Compose to read again.
                Holds::Text(text.replace("$$", "$"))
            } else {
                continue;
            };
            out.push(Given { top, key: key.clone(), holds });
        }
    }
    out
}

/// Makes `given` the file at `machine_path` (as the Linux machine sees it), mounted like any
/// other secret or config file.
pub fn mount(checked: &mut Value, given: &Given, machine_path: &str) {
    if let Some(def) = checked.get_mut(given.top).and_then(|defs| defs.get_mut(&given.key)).and_then(Value::as_object_mut) {
        def.remove("environment");
        def.remove("content");
        def.insert("file".into(), machine_path.replace('$', "$$").into());
    }
}
