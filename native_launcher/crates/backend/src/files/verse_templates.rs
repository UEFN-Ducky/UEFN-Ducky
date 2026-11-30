//! The person's and the AI's own Verse templates (`panel_verse_templates.py` on
//! `verse_template_assets.py`): one JSON file each in `<app data>/verse_templates`, ids
//! `custom:<hex>`. Never Store/plugin packs. `ducky_verse_template_apply` makes the
//! template's files in the open project through the pipeline (the Content pane's
//! new-folder / new-Verse-file, [`super::project_ops`]).
#![allow(clippy::disallowed_methods)]

use std::fs;
use std::path::PathBuf;

use serde_json::{json, Value};

use super::tools::Call;
use crate::store::pyjson::{pystr, truthy};
use crate::tools::core::{answer, arg_bool, arg_str, tool_json};

const PREFIX: &str = "custom:";
const MAX_FILE_CHARS: usize = 200 * 1024;
const MAX_FILES: usize = 40;

struct File {
    path: String,
    content: String,
}

pub(crate) struct Entry {
    id: String,
    name: String,
    icon: String,
    content: String,
    folder: String,
    files: Vec<File>,
}

impl Entry {
    pub(crate) fn to_dict(&self) -> Value {
        let mut out = json!({"id": self.id, "name": self.name, "icon": self.icon, "content": self.content, "kind": "custom"});
        if !self.folder.is_empty() {
            out["folder"] = json!(self.folder);
        }
        if !self.files.is_empty() {
            out["files"] = self.files.iter().map(|f| json!({"path": f.path, "content": f.content})).collect();
        }
        out
    }
}

fn dir() -> PathBuf {
    crate::app_data_dir().join("verse_templates")
}

fn chars(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

/// `str(value or "")`.
fn or_empty(value: Option<&Value>) -> String {
    value.filter(|v| truthy(v)).map(pystr).unwrap_or_default()
}

/// `_custom_id_from_style`: the file name of a `custom:[a-z0-9]{8,32}` id.
fn slug(template_id: &str) -> Option<String> {
    let slug = template_id.trim().strip_prefix(PREFIX)?;
    ((8..=32).contains(&slug.len()) && slug.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())).then(|| slug.to_string())
}

fn validate_folder(folder: &str) -> Result<String, String> {
    let cleaned = folder.trim().replace('\\', "/");
    if cleaned.is_empty() {
        return Ok(cleaned);
    }
    if cleaned.contains('/') || cleaned.contains(':') || cleaned.starts_with('.') {
        return Err(format!("Invalid folder name: {}", super::paths::pyrepr(folder)));
    }
    Ok(chars(&cleaned, 80))
}

fn validate_rel_path(path: &str) -> Result<String, String> {
    let cleaned = path.trim().replace('\\', "/");
    let parts: Vec<&str> = cleaned.split('/').filter(|p| !p.is_empty()).collect();
    if cleaned.is_empty() || cleaned.starts_with('/') || cleaned.split('/').any(|p| p == "..") || parts.is_empty() || parts.iter().any(|p| *p == "." || *p == "..") {
        return Err(format!("Invalid file path: {}", super::paths::pyrepr(path)));
    }
    Ok(parts.join("/"))
}

/// `_normalize_files`.
fn normalize_files(raw: &Value) -> Result<Vec<File>, String> {
    if raw.is_null() {
        return Ok(Vec::new());
    }
    let items = raw.as_array().ok_or("files must be a list of {path, content}")?;
    if items.len() > MAX_FILES {
        return Err(format!("at most {MAX_FILES} files per template"));
    }
    let mut out: Vec<File> = Vec::new();
    for item in items {
        let item = item.as_object().ok_or("each file must be an object with path and content")?;
        let path = validate_rel_path(&or_empty(item.get("path")))?;
        if out.iter().any(|f| f.path == path) {
            return Err(format!("duplicate file path: {path}"));
        }
        let content = item.get("content").filter(|v| !v.is_null()).map(pystr).unwrap_or_default();
        if content.chars().count() > MAX_FILE_CHARS {
            return Err(format!("file {path} exceeds {MAX_FILE_CHARS} chars"));
        }
        out.push(File { path, content });
    }
    Ok(out)
}

/// `_read_entry`: None for a file that is not a template.
fn read_entry(path: &std::path::Path) -> Option<Entry> {
    let data: Value = serde_json::from_str(&fs::read_to_string(path).ok()?).ok()?;
    let data = data.as_object()?;
    let text = |key: &str| data.get(key).map(pystr).unwrap_or_default();
    let (id, name, icon) = (text("id").trim().to_string(), text("name").trim().to_string(), text("icon").trim().to_string());
    if id.is_empty() || name.is_empty() || icon.is_empty() {
        return None;
    }
    let folder = or_empty(data.get("folder")).trim().to_string();
    let files = normalize_files(data.get("files").unwrap_or(&Value::Null)).unwrap_or_default();
    Some(Entry { id, name, icon, content: text("content"), folder, files })
}

pub(crate) fn list() -> Vec<Entry> {
    let mut entries: Vec<(String, Entry)> = fs::read_dir(dir())
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("json")))
        .filter_map(|p| read_entry(&p))
        .map(|e| (e.name.to_lowercase(), e))
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    entries.into_iter().map(|(_, e)| e).collect()
}

pub(crate) fn get(template_id: &str) -> Option<Entry> {
    let path = dir().join(format!("{}.json", slug(template_id)?));
    path.is_file().then(|| read_entry(&path)).flatten()
}

pub(crate) fn list_answer() -> Value {
    let rows: Vec<Value> = list()
        .iter()
        .map(|e| {
            let count = if e.files.is_empty() { usize::from(!e.content.is_empty()) } else { e.files.len() };
            json!({"id": e.id, "name": e.name, "icon": e.icon, "folder": e.folder, "file_count": count,
                   "paths": e.files.iter().map(|f| f.path.as_str()).collect::<Vec<_>>()})
        })
        .collect();
    json!({"ok": true, "count": rows.len(), "templates": rows})
}

pub(crate) fn get_answer(template_id: &str) -> Value {
    match get(template_id) {
        Some(entry) => json!({"ok": true, "template": entry.to_dict()}),
        None => json!({"ok": false, "error": format!("Custom template not found: {template_id}. Only custom:… ids — Store/plugin templates use verse_template_get.")}),
    }
}

/// `save_custom_verse_template`.
pub(crate) fn save(args: &Value) -> Result<Entry, String> {
    // `_parse_files_json` runs first, as in the tool.
    let raw = arg_str(args, "files_json");
    let files_json = if raw.trim().is_empty() { Value::Null } else { serde_json::from_str(raw.trim()).map_err(|err| format!("invalid files_json: {err}"))? };
    let name = arg_str(args, "name").trim().to_string();
    if name.is_empty() {
        return Err("Template name is required".into());
    }
    if name.chars().count() > 64 {
        return Err("Template name is too long".into());
    }
    let icon = arg_str(args, "icon");
    let icon = chars(if icon.is_empty() { "📄" } else { icon.trim() }, 16);
    if icon.is_empty() {
        return Err("Template icon is required".into());
    }
    let mut folder = validate_folder(&arg_str(args, "folder"))?;
    let files = normalize_files(&files_json)?;
    if !files.is_empty() && folder.is_empty() {
        let kept: String = name.replace(' ', "").chars().filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-').collect();
        folder = chars(if kept.is_empty() { "Pack" } else { &kept }, 80);
    }
    if !folder.is_empty() && files.is_empty() {
        return Err("multi-file templates need at least one file in files[]".into());
    }
    let content = arg_str(args, "content");
    let content = if !content.trim().is_empty() { content } else { files.first().map(|f| f.content.clone()).unwrap_or_default() };
    let tid = arg_str(args, "template_id").trim().to_string();
    let (id, slug) = if tid.is_empty() {
        let hex = crate::agent::plans::tree::new_id(12);
        (format!("{PREFIX}{hex}"), hex)
    } else {
        let slug = slug(&tid).ok_or("Invalid custom template id — Store/plugin templates cannot be edited")?;
        if get(&tid).is_none() {
            return Err(format!("Custom template not found: {tid}"));
        }
        (tid, slug)
    };
    let entry = Entry { id, name, icon, content, folder, files };
    fs::create_dir_all(dir()).map_err(|err| err.to_string())?;
    let text = serde_json::to_string_pretty(&entry.to_dict()).map_err(|err| err.to_string())? + "\n";
    fs::write(dir().join(format!("{slug}.json")), text).map_err(|err| err.to_string())?;
    Ok(entry)
}

pub(crate) fn delete_answer(template_id: &str, confirm: bool) -> Value {
    if !confirm {
        return json!({"ok": false, "error": "confirm=true required to delete"});
    }
    if !template_id.trim().starts_with(PREFIX) {
        return json!({"ok": false, "error": "Only custom:… templates can be deleted (not Store/plugin packs)"});
    }
    let path = slug(template_id).map(|s| dir().join(format!("{s}.json"))).filter(|p| p.is_file());
    match path.map(fs::remove_file) {
        Some(Ok(())) => json!({"ok": true, "id": template_id, "deleted": true}),
        _ => json!({"ok": false, "error": format!("Custom template not found: {template_id}")}),
    }
}

/// `re.sub(r"[^a-zA-Z0-9_]+", "_", name).strip("_") or "NewDevice"`.
fn base_name(name: &str) -> String {
    let (mut out, mut run) = (String::new(), false);
    for c in name.chars() {
        let kept = c.is_ascii_alphanumeric() || c == '_';
        if kept {
            out.push(c);
        } else if !run {
            out.push('_');
        }
        run = !kept;
    }
    let out = out.trim_matches('_');
    if out.is_empty() { "NewDevice".into() } else { out.into() }
}

fn numbered(file_name: &str, n: usize) -> String {
    match file_name.len().checked_sub(6).filter(|&cut| file_name.is_char_boundary(cut) && file_name[cut..].eq_ignore_ascii_case(".verse")) {
        Some(cut) => format!("{}_{n}.verse", &file_name[..cut]),
        None => format!("{file_name}_{n}"),
    }
}

/// `apply_custom_verse_template` after the entry is found: `Err` = what Python raised.
fn materialize(call: &Call, entry: &Entry, parent: &str, created: &mut Vec<String>) -> Result<Value, String> {
    let ops = call.ops();
    let exists = |err: &String| err.contains("Already exists");
    let mut pack_root = parent.to_string();
    let pack_files: Vec<(String, String)> = if entry.files.is_empty() {
        vec![(format!("{}.verse", base_name(&entry.name)), entry.content.clone())]
    } else {
        let folder = entry.folder.trim().replace('\\', "/").trim_matches('/').to_string();
        if !folder.is_empty() && !folder.split('/').any(|p| p == "..") {
            let mut made = None;
            for n in 0..50 {
                let candidate = if n == 0 { folder.clone() } else { format!("{folder}{}", n + 1) };
                match ops.create_folder(parent, &candidate) {
                    Ok(out) => {
                        made = Some(pystr(&out["path"]));
                        break;
                    }
                    Err(err) if exists(&err) => {}
                    Err(err) => return Err(err),
                }
            }
            let Some(made) = made else { return Ok(json!({"ok": false, "error": format!("could not create folder {folder}")})) };
            pack_root = made.clone();
            created.push(made);
        }
        entry.files.iter().map(|f| (f.path.clone(), f.content.clone())).collect()
    };
    let mut made_dirs = vec![pack_root.clone()];
    for (path, content) in pack_files {
        let rel = path.replace('\\', "/").trim_start_matches('/').to_string();
        let parts: Vec<&str> = rel.split('/').filter(|p| !p.is_empty()).collect();
        if rel.is_empty() || rel.split('/').any(|p| p == "..") || parts.is_empty() {
            continue;
        }
        let (file_name, segs) = parts.split_last().expect("parts is not empty");
        let mut dir_path = pack_root.clone();
        for seg in segs {
            let next = format!("{dir_path}/{seg}");
            if made_dirs.contains(&next) {
                dir_path = next;
                continue;
            }
            // ponytail: any refusal here falls back to the path, as Python's ValueError does.
            dir_path = match ops.create_folder(&dir_path, seg) {
                Ok(out) => {
                    let made = pystr(&out["path"]);
                    created.push(made.clone());
                    made
                }
                Err(_) => next,
            };
            made_dirs.push(dir_path.clone());
        }
        let mut written = false;
        for n in 0..50 {
            let candidate = if n == 0 { file_name.to_string() } else { numbered(file_name, n + 1) };
            match ops.create_file(&dir_path, &candidate, &content, true) {
                Ok(out) => {
                    created.push(pystr(&out["path"]));
                    written = true;
                    break;
                }
                Err(err) if exists(&err) => {}
                Err(err) => return Err(err),
            }
        }
        if !written {
            return Ok(json!({"ok": false, "error": format!("could not create file {file_name}"), "created": created}));
        }
    }
    let pack = !entry.files.is_empty();
    Ok(json!({"ok": true, "id": entry.id, "folder": if pack { pack_root.as_str() } else { "" }, "files": created, "kind": if pack { "pack" } else { "file" }}))
}

async fn apply_answer(args: &Value, identity: &Value) -> Value {
    let tid = arg_str(args, "template_id").trim().to_string();
    if !tid.starts_with(PREFIX) {
        return json!({"ok": false, "error": store_template_hint(&tid).await});
    }
    let Some(entry) = get(&tid) else { return json!({"ok": false, "error": format!("Custom template not found: {tid}")}) };
    let parent = if args.get("parent_relative").is_some() { arg_str(args, "parent_relative") } else { "Content/Verse".into() };
    let parent = parent.trim().replace('\\', "/").trim_matches('/').to_string();
    let parent = if parent.is_empty() { "Content/Verse".to_string() } else { parent };
    let call = match Call::of(identity, "ducky_verse_template_apply").await {
        Ok(call) => call,
        Err(err) => return json!({"ok": false, "error": err, "created": []}),
    };
    let done = tokio::task::spawn_blocking(move || {
        let mut created = Vec::new();
        materialize(&call, &entry, &parent, &mut created).unwrap_or_else(|err| json!({"ok": false, "error": err, "created": created}))
    })
    .await;
    done.unwrap_or_else(|stopped| json!({"ok": false, "error": stopped.to_string(), "created": []}))
}

/// `_store_template_hint`: the Store plugin that owns `plugin:<pid>:<id>`, or that it is off.
async fn store_template_hint(template_id: &str) -> String {
    let parts: Vec<&str> = template_id.splitn(3, ':').collect();
    let (pid, bare) = if parts.len() == 3 && parts[0] == "plugin" { (parts[1], parts[2]) } else { ("", template_id) };
    let contrib = match crate::plugins::pool() {
        Some(pool) => {
            let asked = json!({"method": "get_uefn_plugin_contributions", "args": {}});
            crate::plugins::panel_methods::merge_contributions(pool.broadcast("panel_method", asked, std::time::Duration::from_secs(10)).await)
        }
        None => json!({}),
    };
    let rows = contrib.get("verse_templates").and_then(Value::as_array).cloned().unwrap_or_default();
    let row = rows.iter().filter_map(Value::as_object).find(|r| r.get("id").and_then(Value::as_str) == Some(bare) && (pid.is_empty() || r.get("plugin_id").and_then(Value::as_str) == Some(pid)));
    if let Some(row) = row {
        let owner = row.get("plugin_id").map(pystr).unwrap_or_else(|| "None".into());
        return format!("{template_id} is a Store template from plugin '{owner}': call verse_template_apply(template_id='{template_id}') instead (this tool applies custom:… templates only)");
    }
    if !pid.is_empty() {
        return format!("plugin '{pid}' is off or removed, so {template_id} is unavailable: turn '{pid}' on in the Store, then call verse_template_apply");
    }
    format!("unknown template_id: {template_id}. This tool applies custom:… templates; Store packs use verse_template_apply (verse_template_list shows their ids)")
}

pub async fn ducky_verse_template_list(args: Value, _identity: Value) -> Value {
    answer("ducky_verse_template_list", Ok(tool_json(&list_answer(), arg_bool(&args, "pretty"))))
}

pub async fn ducky_verse_template_get(args: Value, _identity: Value) -> Value {
    answer("ducky_verse_template_get", Ok(tool_json(&get_answer(&arg_str(&args, "template_id")), arg_bool(&args, "pretty"))))
}

pub async fn ducky_verse_template_save(args: Value, _identity: Value) -> Value {
    let out = match save(&args) {
        Ok(entry) => json!({"ok": true, "template": entry.to_dict()}),
        Err(err) => json!({"ok": false, "error": err}),
    };
    answer("ducky_verse_template_save", Ok(tool_json(&out, arg_bool(&args, "pretty"))))
}

pub async fn ducky_verse_template_delete(args: Value, _identity: Value) -> Value {
    let out = delete_answer(&arg_str(&args, "template_id"), arg_bool(&args, "confirm"));
    answer("ducky_verse_template_delete", Ok(tool_json(&out, arg_bool(&args, "pretty"))))
}

pub async fn ducky_verse_template_apply(args: Value, identity: Value) -> Value {
    let out = apply_answer(&args, &identity).await;
    answer("ducky_verse_template_apply", Ok(tool_json(&out, arg_bool(&args, "pretty"))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_names_and_paths_follow_python() {
        assert_eq!(slug("custom:abcd1234").as_deref(), Some("abcd1234"));
        assert_eq!(slug("custom:ABCD1234"), None);
        assert_eq!(slug("custom:abc"), None);
        assert_eq!(base_name("My Cool -- Device!"), "My_Cool_Device");
        assert_eq!(base_name("!!"), "NewDevice");
        assert_eq!(base_name("a_!b"), "a__b");
        assert_eq!(numbered("a.verse", 2), "a_2.verse");
        assert_eq!(numbered("a", 3), "a_3");
        assert_eq!(validate_rel_path("a//b\\c.verse").as_deref(), Ok("a/b/c.verse"));
        assert!(validate_rel_path("a/../b").is_err() && validate_rel_path("/a").is_err() && validate_rel_path("./").is_err());
        assert!(validate_folder("a/b").is_err() && validate_folder(".x").is_err());
    }
}
