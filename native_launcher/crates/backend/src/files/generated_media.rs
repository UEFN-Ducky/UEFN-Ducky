//! Media agents and tools made for a chat (`frontend/ui_web/generated_images.py`): pictures,
//! videos, sounds and motion scenes, kept in app data's `generated_images` folder with an
//! `index.json`. User data: never pruned, never the project, never `tool_captures`.
#![allow(clippy::disallowed_methods)] // blocking file work: callers run it in spawn_blocking

use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use regex::{Regex, RegexBuilder};
use serde_json::{json, Map, Value};

const INDEX: &str = "index.json";
// Image tools that predate plugin-declared generators.
const IMAGE_TOOLS: [&str; 4] = ["meshy_text_to_image", "photoshop_generate_image", "openai.image", "google.image"];
const IMAGE_SUFFIXES: [&str; 4] = ["png", "jpg", "jpeg", "webp"];
const EXT_BY_MIME: [(&str, &str); 14] = [
    ("image/jpeg", ".jpg"), ("image/jpg", ".jpg"), ("image/webp", ".webp"), ("image/png", ".png"),
    ("video/mp4", ".mp4"), ("video/webm", ".webm"), ("video/quicktime", ".mov"),
    ("audio/mpeg", ".mp3"), ("audio/mp3", ".mp3"), ("audio/wav", ".wav"), ("audio/x-wav", ".wav"),
    ("audio/ogg", ".ogg"), ("audio/mp4", ".m4a"), ("text/html", ".html"),
];

static NAME_RE: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"^[A-Za-z0-9._-]+\.(?:png|jpe?g|webp|mp4|webm|mov|mp3|wav|ogg|m4a|html)$").case_insensitive(true).build().unwrap()
});

fn suffix(name: &str) -> String {
    Path::new(name).extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default()
}

fn file_name(path: &str) -> String {
    Path::new(path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// `media_kind`: image | video | audio | motion, "" for none of them.
pub fn media_kind(name: &str) -> &'static str {
    match suffix(name).as_str() {
        "png" | "jpg" | "jpeg" | "webp" => "image",
        "mp4" | "webm" | "mov" => "video",
        "mp3" | "wav" | "ogg" | "m4a" => "audio",
        "html" => "motion",
        _ => "",
    }
}

pub fn dir() -> PathBuf {
    // Every chat turn reads this folder: a test's pictures stay out of the person's own.
    if cfg!(test) {
        return std::env::temp_dir().join(format!("ducky-generated-media-{}", std::process::id()));
    }
    crate::app_data_dir().join("generated_images")
}

/// `build_generated_image_url`: signed (`known::signed_path`) so the macOS and Linux
/// window's `<img>` passes the guard; plain with no secret file.
pub fn url(name: &str) -> String {
    url_with(crate::workflows::nodes::files::page_port(&crate::app_data_dir()), name, crate::local_secret().as_deref())
}

fn url_with(port: i64, name: &str, secret: Option<&str>) -> String {
    let name = Path::new(name).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    format!("http://127.0.0.1:{port}{}", crate::sources::known::signed_path_with(secret, "generated-images", &name, &name))
}

fn mime_for(path: &Path) -> String {
    crate::api::file_kinds::mime_for_path(&path.file_name().unwrap_or_default().to_string_lossy()).to_string()
}

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or_default()
}

fn hex8() -> String {
    crate::api::uuid4().replace('-', "").chars().take(8).collect()
}

/// `resolve_generated_image_path`: a stored file for `/generated-images/<name>`.
pub fn resolve(filename: &str) -> Result<PathBuf, String> {
    let name = file_name(filename);
    if !NAME_RE.is_match(&name) {
        return Err("Invalid generated image name".into());
    }
    let root = super::paths::real_path(&dir());
    let target = super::paths::real_path(&root.join(&name));
    if !target.starts_with(&root) || !target.is_file() {
        return Err("Not a file".into());
    }
    Ok(target)
}

fn load_index() -> Vec<Value> {
    let Ok(bytes) = std::fs::read(dir().join(INDEX)) else { return Vec::new() };
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Array(rows)) => rows.into_iter().filter(Value::is_object).collect(),
        _ => Vec::new(),
    }
}

fn save_index(rows: &[Value]) -> Result<(), String> {
    let text = serde_json::to_string_pretty(rows).map_err(|e| e.to_string())?;
    std::fs::write(dir().join(INDEX), text).map_err(|e| e.to_string())
}

fn row_name(row: &Value) -> String {
    [&row["name"], &row["filename"]].iter().filter_map(|v| v.as_str()).find(|s| !s.is_empty()).unwrap_or_default().to_string()
}

/// What [`save`] is told about a file besides its bytes.
#[derive(Default)]
pub struct Meta<'a> {
    pub prompt: &'a str,
    pub gateway: &'a str,
    pub model: &'a str,
    pub filename: &'a str,
    pub mime: &'a str,
    pub conv_id: &'a str,
}

/// `save_generated_image`: keep the bytes under a free name and put the row first in the index.
pub fn save(raw: &[u8], meta: &Meta) -> Value {
    if raw.is_empty() {
        return json!({"ok": false, "error": "empty image"});
    }
    match save_inner(raw, meta) {
        Ok(row) => row,
        Err(err) => json!({"ok": false, "error": err}),
    }
}

fn save_inner(raw: &[u8], meta: &Meta) -> Result<Value, String> {
    let dest_dir = dir();
    std::fs::create_dir_all(&dest_dir).map_err(|e| e.to_string())?;
    let mime = if meta.mime.is_empty() { "image/png" } else { meta.mime };
    let base = mime.split(';').next().unwrap_or_default().trim().to_lowercase();
    let ext = EXT_BY_MIME.iter().find(|(m, _)| *m == base).map_or(".png", |(_, e)| *e);
    let fresh = || format!("gen_{}_{}{ext}", now() as i64, hex8());
    let mut name = if meta.filename.is_empty() { fresh() } else { file_name(meta.filename) };
    if !NAME_RE.is_match(&name) {
        name = fresh();
    }
    if dest_dir.join(&name).exists() {
        // Another picture (maybe another chat's) has this name: never take over its row.
        let path = Path::new(&name);
        let stem = path.file_stem().unwrap_or_default().to_string_lossy();
        let dot = path.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
        name = format!("{stem}_{}{dot}", hex8());
    }
    let dest = dest_dir.join(&name);
    std::fs::write(&dest, raw).map_err(|e| e.to_string())?;
    let row = json!({
        "ok": true, "name": name, "path": dest.to_string_lossy(), "filename": name, "media_url": url(&name),
        "prompt": meta.prompt, "gateway": meta.gateway, "model": meta.model, "created": now(), "bytes": raw.len(),
        "mime": mime, "kind": media_kind(&name), "conv_id": meta.conv_id,
    });
    let mut rows: Vec<Value> = load_index().into_iter().filter(|r| r["name"].as_str() != Some(name.as_str())).collect();
    let mut kept = row.as_object().cloned().unwrap_or_default();
    kept.remove("ok");
    rows.insert(0, Value::Object(kept));
    save_index(&rows)?;
    Ok(row)
}

/// `list_generated_images`: the index rows whose file is still there.
pub fn list() -> Vec<Value> {
    let root = dir();
    load_index()
        .into_iter()
        .filter_map(|mut row| {
            let name = row_name(&row);
            let path = root.join(&name);
            (!name.is_empty() && path.is_file()).then(|| {
                row["path"] = json!(path.to_string_lossy());
                row["media_url"] = json!(url(&name));
                row
            })
        })
        .collect()
}

/// `is_image_tool`. ponytail: the plugins' declared `image_generators` are not added yet;
/// the name rules catch most of them.
pub fn is_image_tool(tool: &str) -> bool {
    IMAGE_TOOLS.contains(&tool) || tool.ends_with(".image") || tool.contains("_to_image") || tool.contains("generate_image")
}

/// `_as_dict`: a tool result as an object, `data`'s fields lifted up.
fn as_dict(result: &Value) -> Map<String, Value> {
    let parsed = match result {
        Value::String(text) => serde_json::from_str(text).unwrap_or(Value::Null),
        other => other.clone(),
    };
    let Value::Object(mut map) = parsed else { return Map::new() };
    if let Some(Value::Object(data)) = map.get("data").cloned() {
        map.remove("data");
        let mut out = data;
        out.extend(map);
        return out;
    }
    map
}

fn str_of(value: Option<&Value>) -> String {
    value.and_then(Value::as_str).unwrap_or_default().to_string()
}

/// `_paths_in`: the file paths a tool result names.
fn paths_in(data: &Map<String, Value>) -> Vec<String> {
    let mut paths: Vec<String> = Vec::new();
    for item in data.get("downloaded").and_then(Value::as_array).into_iter().flatten() {
        paths.push(match item {
            Value::Object(o) => [o.get("path"), o.get("file")].into_iter().map(str_of).find(|s| !s.is_empty()).unwrap_or_default(),
            other => str_of(Some(other)),
        });
    }
    paths.extend(["path", "output_path", "file", "saved_path"].iter().map(|k| str_of(data.get(*k))));
    if let Some(Value::Object(media)) = data.get("media") {
        paths.push(str_of(media.get("path")));
    }
    let mut seen = Vec::new();
    for p in paths.into_iter().filter(|p| !p.is_empty()) {
        if !seen.contains(&p) {
            seen.push(p);
        }
    }
    seen
}

/// `_media_paths_in`: videos, sounds and `*.motion.html` scenes a result names.
fn media_paths_in(data: &Map<String, Value>) -> Vec<PathBuf> {
    paths_in(data)
        .into_iter()
        .filter(|p| {
            let name = file_name(p);
            matches!(media_kind(&name), "video" | "audio") || (media_kind(&name) == "motion" && name.to_lowercase().ends_with(".motion.html"))
        })
        .map(PathBuf::from)
        .collect()
}

/// `_images_in`: `(file name, bytes, mime)` for each picture a result names or carries.
fn images_in(data: &Map<String, Value>) -> Vec<(String, Vec<u8>, String)> {
    let mut out = Vec::new();
    for raw in paths_in(data) {
        let path = PathBuf::from(&raw);
        if IMAGE_SUFFIXES.contains(&suffix(&raw).as_str()) && path.is_file() {
            if let Ok(bytes) = std::fs::read(&path) {
                out.push((file_name(&raw), bytes, mime_for(&path)));
            }
        }
    }
    let b64 = ["data_base64", "b64_json", "image_base64"].iter().map(|k| str_of(data.get(*k))).find(|s| !s.is_empty()).unwrap_or_default();
    if !b64.is_empty() && out.is_empty() {
        if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64.trim()) {
            let mime = Some(str_of(data.get("mime"))).filter(|m| !m.is_empty()).unwrap_or_else(|| "image/png".into());
            out.push((String::new(), bytes, mime));
        }
    }
    out
}

/// `note_media_file`: keep a picture, video, sound or motion scene made for a chat.
pub fn note_media_file(path: &Path, conv_id: &str, gateway: &str, prompt: &str) -> Option<Value> {
    let name = path.file_name()?.to_string_lossy().into_owned();
    if conv_id.is_empty() || media_kind(&name).is_empty() || !path.is_file() {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    let mime = mime_for(path);
    Some(save(&bytes, &Meta { prompt, gateway, filename: &name, mime: &mime, conv_id, ..Meta::default() }))
}

/// `note_tool_images`: keep the media a tool made in a chat (`conv_id`: the calling chat;
/// none, as in a workflow, keeps nothing).
pub fn note_tool_images(tool: &str, result: &Value, conv_id: &str) -> Vec<Value> {
    let image_tool = is_image_tool(tool);
    let data = as_dict(result);
    let media = media_paths_in(&data);
    if (!image_tool && media.is_empty()) || conv_id.is_empty() {
        return Vec::new();
    }
    let prompt = ["prompt", "revised_prompt"].iter().map(|k| str_of(data.get(*k))).find(|s| !s.is_empty()).unwrap_or_default();
    let mut kept: Vec<Value> = media.iter().filter_map(|p| note_media_file(p, conv_id, tool, &prompt)).collect();
    if image_tool {
        let model = str_of(data.get("model"));
        for (name, raw, mime) in images_in(&data) {
            kept.push(save(&raw, &Meta { prompt: &prompt, gateway: tool, model: &model, filename: &name, mime: &mime, conv_id }));
        }
    }
    kept
}

/// `turn_attachments`: the media made for this chat since `since`, oldest first, as references.
pub fn turn_attachments(conv_id: &str, since: f64) -> Vec<Value> {
    if conv_id.is_empty() {
        return Vec::new();
    }
    let root = dir();
    let created = |r: &Value| r["created"].as_f64().unwrap_or(0.0);
    let mut rows: Vec<Value> = load_index().into_iter().filter(|r| r["conv_id"].as_str() == Some(conv_id) && created(r) >= since).collect();
    rows.sort_by(|a, b| created(a).total_cmp(&created(b)));
    rows.iter()
        .filter_map(|row| {
            let name = row["name"].as_str().filter(|n| !n.is_empty() && root.join(n).is_file())?;
            let kind = media_kind(name);
            let mime = row["mime"].as_str().filter(|m| !m.is_empty()).unwrap_or("image/png");
            let mut att = json!({"kind": kind, "name": name, "mime": mime, "generated": name});
            if kind != "image" {
                att["path"] = json!(root.join(name).to_string_lossy()); // the card's Open in Media Kit / Export use the file
            }
            Some(att)
        })
        .collect()
}

/// `hydrate_generated`: a picture with its bytes, the rest by URL.
pub fn hydrate(raw: &Value) -> Value {
    let Ok(path) = resolve(raw["generated"].as_str().unwrap_or_default()) else { return raw.clone() };
    let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let mut out = raw.clone();
    if media_kind(&name) != "image" {
        // ponytail: videos are never base64'd into the chat; the panel server streams them.
        out["path"] = json!(path.to_string_lossy());
        out["media_url"] = json!(url(&name));
    } else if let Ok(bytes) = std::fs::read(&path) {
        out["data_base64"] = json!(base64::engine::general_purpose::STANDARD.encode(bytes));
    }
    out
}

#[cfg(test)]
mod signed_link_tests {
    use super::url_with;

    #[test]
    fn generated_image_links_are_signed() {
        let sig = crate::sources::known::media_signature("s3cret", "generated-images/cat.png");
        assert_eq!(url_with(4199, "cat.png", Some("s3cret")), format!("http://127.0.0.1:4199/generated-images/~{sig}/cat.png"));
        assert_eq!(url_with(4199, "sub/cat.png", None), "http://127.0.0.1:4199/generated-images/cat.png");
    }
}
