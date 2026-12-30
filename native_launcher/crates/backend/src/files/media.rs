//! A chat's files on disk and the media the panel serves (`conversation_attachments.py`,
//! `tool_captures.py`, `project_media.py`): attachments saved under
//! `chats/projects/<project>/conversations/<chat>/attachments`, read back for the chat, and
//! the checks behind `/chat-attachments/`, `/tool-captures/`, `/project-media/` and
//! `/model-files/`. Saving a screenshot is `tools_window::save_capture`'s, not repeated here.
#![allow(clippy::disallowed_methods)] // blocking file work: callers run it in spawn_blocking

use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use regex::{Regex, RegexBuilder};
use serde_json::{json, Map, Value};
use unicode_normalization::UnicodeNormalization;

use super::ignore::{IgnorePolicy, DENIED};
use super::paths::real_path;

pub const NO_CHAT_CAPTURE_ERROR: &str = "Screenshot was not saved: no active chat.";
const VIDEO_MIME_EXT: [(&str, &str); 4] = [("video/mp4", ".mp4"), ("video/webm", ".webm"), ("video/quicktime", ".mov"), ("video/x-matroska", ".mkv")];
const MEDIA_KINDS: [&str; 4] = ["image", "model", "audio", "video"];

fn ci(pattern: &str) -> Regex {
    RegexBuilder::new(pattern).case_insensitive(true).build().unwrap()
}

static UNSAFE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^A-Za-z0-9._-]+").unwrap());
static CONV_ID_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9._-]{1,80}$").unwrap());
static CHAT_FILE_RE: LazyLock<Regex> = LazyLock::new(|| ci(r"^[A-Za-z0-9._-]+\.(?:png|jpe?g|webp|mp4|webm|mov|mkv)$"));
static CAPTURE_RE: LazyLock<Regex> = LazyLock::new(|| ci(r"^[A-Za-z0-9._-]+\.(?:png|jpe?g|webp)$"));

fn name_of(path: &str) -> String {
    Path::new(path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

fn s(value: &Value, key: &str) -> String {
    value.get(key).and_then(Value::as_str).unwrap_or_default().to_string()
}

fn ms_now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or_default()
}

/// `_safe_attachment_filename`: ASCII-folded, unsafe runs as `_`, at most 120 characters.
pub fn safe_attachment_filename(name: &str) -> String {
    let base = Some(name_of(name)).filter(|b| !b.is_empty()).unwrap_or_else(|| "attachment".into());
    // Fold to ASCII so stored names always match the media-serving URL patterns.
    let ascii: String = base.nfkd().filter(char::is_ascii).collect();
    let safe = UNSAFE.replace_all(&ascii, "_");
    let safe = safe.trim_matches(['.', '_']);
    let safe = if safe.is_empty() { "attachment" } else { safe };
    safe.chars().take(120).collect()
}

/// `get_conversations_dir`: the one chat list's conversations folder.
pub fn conversations_dir() -> PathBuf {
    crate::app_data_dir().join("chats").join("projects").join(crate::store::plans::ONE_LIST_PROJECT).join("conversations")
}

/// `chat_attachments_dir`: a valid chat id's attachments folder.
pub fn chat_attachments_dir(conv_id: &str, create: bool) -> Option<PathBuf> {
    let cid = conv_id.trim();
    if !CONV_ID_RE.is_match(cid) {
        return None;
    }
    let path = conversations_dir().join(cid).join("attachments");
    if create {
        std::fs::create_dir_all(&path).ok()?;
    }
    Some(path)
}

const MAX_IMAGE_BYTES: u64 = 20 * 1024 * 1024;

/// The file behind a composer video (`_parse_video`): its upload (`staged_id`), a copy Ducky
/// keeps (`abs_path`: staging or a chat's attachments) or a caller's own `file_path`.
fn video_source(att: &Value, name: &str, policy: &IgnorePolicy) -> Result<PathBuf, String> {
    let file_path = s(att, "file_path");
    if !file_path.is_empty() {
        return Ok(PathBuf::from(file_path));
    }
    let app = crate::app_data_dir();
    let staged = s(att, "staged_id");
    if !staged.trim().is_empty() {
        return crate::agent::turn::video::resolve_staged(&app, policy, &staged);
    }
    let abs = s(att, "abs_path");
    let suffixes: Vec<&str> = VIDEO_MIME_EXT.iter().map(|(_, e)| *e).collect();
    let kept = if abs.trim().is_empty() { None } else { crate::agent::turn::video::safe_media_path(&app, policy, abs.trim(), &suffixes)? };
    kept.ok_or_else(|| format!("Video {} is no longer available — attach it again.", crate::store::pyjson::repr(&json!(name))))
}

/// A picture's bytes: sent inline (`data_base64`), or one this chat or another already saved
/// (`stored_conv_id` + `attachments/<name>`, a re-sent picture). None: nothing to save.
fn image_bytes(att: &Value, name: &str, policy: &IgnorePolicy) -> Result<Option<Vec<u8>>, String> {
    let b64 = s(att, "data_base64");
    if !b64.is_empty() {
        let body = crate::agent_host::attachments::strip_data_url_prefix(&b64);
        // Unreadable base64 is empty bytes: the caller names it as not attached.
        return Ok(Some(base64::engine::general_purpose::STANDARD.decode(body.as_bytes()).unwrap_or_default()));
    }
    let from = s(att, "stored_conv_id");
    if from.is_empty() {
        return Ok(None);
    }
    let path = s(att, "path");
    if path != format!("attachments/{}", name_of(&path)) {
        return Err("Invalid attachment reference".into());
    }
    let full = resolve_chat_attachment(&from, &name_of(&path), true)?;
    policy.require(&full)?;
    if std::fs::metadata(&full).map_err(|e| e.to_string())?.len() > MAX_IMAGE_BYTES {
        return Err(format!("Image {} exceeds 20MB limit", crate::store::pyjson::repr(&json!(name))));
    }
    std::fs::read(&full).map(Some).map_err(|e| e.to_string())
}

/// `persist_message_attachments`: write a message's attachments under the chat's folder.
/// Answers the stored rows and the names of the pictures that could not be saved (the
/// message goes out without them); a denied name, a video whose upload is gone or that
/// can't be copied fails it, so no video is dropped without a word.
pub fn persist_message_attachments(conv_id: &str, message_ts: f64, attachments: &[Value], policy: &IgnorePolicy) -> Result<(Vec<Value>, Vec<String>), String> {
    persist_attachments_in(&conversations_dir().join(conv_id), message_ts, attachments, policy)
}

/// [`persist_message_attachments`] into the chat's folder `conv_path`.
fn persist_attachments_in(conv_path: &Path, message_ts: f64, attachments: &[Value], policy: &IgnorePolicy) -> Result<(Vec<Value>, Vec<String>), String> {
    let (mut rows, mut failed) = (Vec::new(), Vec::new());
    if attachments.is_empty() {
        return Ok((rows, failed));
    }
    let att_dir = conv_path.join("attachments");
    policy.require(&att_dir)?;
    std::fs::create_dir_all(&att_dir).map_err(|e| e.to_string())?;
    let ts_tag = (message_ts * 1000.0) as i64;
    for (i, att) in attachments.iter().enumerate() {
        let name = s(att, "name");
        if policy.denied_hint(&name) {
            return Err(DENIED.into());
        }
        let mut filename = format!("{ts_tag}_{i}_{}", safe_attachment_filename(&name));
        let mut full = att_dir.join(&filename);
        policy.require(&full)?;
        let (kind, mime) = (s(att, "kind"), s(att, "mime"));
        if kind == "image" {
            let Some(raw) = image_bytes(att, &name, policy)? else { continue };
            if raw.is_empty() || std::fs::write(&full, raw).is_err() {
                failed.push(name);
                continue;
            }
            let mime = if mime.starts_with("image/") { mime } else { "image/png".to_string() };
            rows.push(json!({"kind": "image", "name": name, "mime": mime, "path": format!("attachments/{filename}")}));
        } else if kind == "video" {
            let source = video_source(att, &name, policy)?;
            let file_path = source.to_string_lossy().into_owned();
            let mime = crate::agent::turn::video::normalize_video_mime(&mime, &name)
                .or_else(|| crate::agent::turn::video::normalize_video_mime("", &file_path))
                .unwrap_or("video/mp4")
                .to_string();
            let ext = VIDEO_MIME_EXT.iter().find(|(m, _)| *m == mime).map_or(".mp4", |(_, e)| *e);
            let suffix = Path::new(&filename).extension().map(|e| format!(".{}", e.to_string_lossy().to_lowercase())).unwrap_or_default();
            if !VIDEO_MIME_EXT.iter().any(|(_, e)| *e == suffix) {
                filename.push_str(ext);
                full = att_dir.join(&filename);
            }
            policy.require(Path::new(&file_path))?;
            policy.require(&full)?;
            let copied = std::fs::copy(&file_path, &full).map_err(|e| format!("Could not save video '{name}': {e}"))?;
            let mut row = json!({"kind": "video", "name": name, "mime": mime, "path": format!("attachments/{filename}"), "size_bytes": copied});
            if crate::store::pyjson::truthy(&att["transcript"]) {
                row["transcript"] = att["transcript"].clone();
            }
            rows.push(row);
        } else if kind == "file" {
            let text = s(att, "text");
            std::fs::write(&full, &text).map_err(|e| e.to_string())?;
            let mime = if mime.is_empty() { "text/plain".to_string() } else { mime };
            let mut row = json!({"kind": "file", "name": name, "mime": mime, "path": format!("attachments/{filename}"), "size_bytes": text.len()});
            // A bundle or a minified file: a copy without its embedded data and with its lines
            // wrapped, so an agent can read it a few hundred lines at a time.
            if crate::agent::turn::media::readable_copy_needed(&text) {
                let readable = crate::agent::turn::media::readable_copy_path(&full);
                policy.require(&readable)?;
                std::fs::write(&readable, crate::agent::turn::media::readable_text(&text)).map_err(|e| e.to_string())?;
                row["readable_path"] = json!(format!("attachments/{}", name_of(&readable.to_string_lossy())));
            }
            rows.push(row);
        }
    }
    Ok((rows, failed))
}

/// A stored attachment as a model step takes it (`MessageAttachment`'s fields, as
/// `runtime_video_dict` and `parse_attachment_dict` made them): a picture's bytes, a file's
/// text, a video's file on disk with its frames as `[path, seconds]`. None: its file is gone.
pub fn for_model(raw: &Value, conv_id: &str, policy: &IgnorePolicy) -> Option<Value> {
    let att = hydrate_attachment(raw, conv_id, false, true, policy);
    let (name, mime) = (s(&att, "name"), s(&att, "mime"));
    match s(&att, "kind").as_str() {
        "image" if !s(&att, "data_base64").is_empty() => Some(json!({"kind": "image", "name": name, "mime": mime, "data_base64": att["data_base64"]})),
        "file" if att["text"].is_string() => Some(json!({"kind": "file", "name": name, "mime": mime, "text": att["text"]})),
        "video" if !s(&att, "abs_path").is_empty() => {
            let frames: Vec<Value> = att["frames"].as_array().into_iter().flatten().map(|f| json!([f["abs_path"], f["t_s"].as_f64().unwrap_or(0.0)])).collect();
            Some(json!({
                "kind": "video", "name": name, "mime": mime, "file_path": att["abs_path"], "size_bytes": att["size_bytes"].as_i64().unwrap_or(0),
                "transcript": s(&att, "transcript"), "frames": frames,
            }))
        }
        _ => None,
    }
}

/// `external_video_hint`: a saved video as a coding agent gets it, by its path.
pub fn video_hint(row: &Value, conv_id: &str) -> String {
    let path = conversations_dir().join(conv_id).join(s(row, "path")).components().collect::<PathBuf>();
    let path = path.to_string_lossy();
    let mut hint = format!(
        "Video file: {path} (referenced, not sent to you). Only if the request needs what is in it: web_video(url=\"{path}\", overview=8) for contact sheets, 8 frames per picture, or frames=[seconds]."
    );
    let transcript = s(row, "transcript");
    if !transcript.is_empty() {
        hint.push_str(&format!("\nTranscript of video:\n{transcript}"));
    }
    hint
}

/// `failed_attachments_line`.
pub fn failed_attachments_line(failed: &[String]) -> String {
    if failed.is_empty() { String::new() } else { format!("Could not attach: {}", failed.join(", ")) }
}

fn ignored(raw: &Value) -> Value {
    json!({"kind": "ignored", "name": s(raw, "name")})
}

/// A chat file's bytes, None for one still sealed to an account: its ciphertext must never
/// reach a model as a picture or as text.
fn plain_bytes(path: &Path) -> Option<Vec<u8>> {
    if crate::store::sealed_file::is_sealed_file(path) {
        return None;
    }
    std::fs::read(path).ok()
}

/// `hydrate_attachment_dict`: a stored attachment with its content (or, for `display`, a
/// picture's URL). `may_open`: the signed-in account owns the chat (`_signed_in_account_may_open`).
/// A file still sealed comes without its content.
/// ponytail: Python read its owner's sealed file in memory; here the owner gets it once
/// sign-in has opened the chat's folder (`sealed_files::open_chat_folder`).
pub fn hydrate_attachment(raw: &Value, conv_id: &str, display: bool, may_open: bool, policy: &IgnorePolicy) -> Value {
    if !raw.is_object() {
        return raw.clone();
    }
    let kind = s(raw, "kind").trim().to_lowercase();
    if crate::store::pyjson::truthy(&raw["generated"]) {
        // A picture an agent made: kept once in Ducky's generated images folder.
        return super::generated_media::hydrate(raw);
    }
    let path = s(raw, "path").trim().to_string();
    if path.is_empty() {
        return raw.clone();
    }
    let conv_path = conversations_dir().join(conv_id);
    // pathlib: `conv_path / path` writes every separator the Windows way.
    let full: PathBuf = conv_path.join(&path).components().collect();
    let full_name = full.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let shown_name = Some(s(raw, "name")).filter(|n| !n.is_empty()).unwrap_or_else(|| full_name.clone());
    if policy.denied(&full) || policy.denied_hint(&shown_name) {
        return ignored(raw);
    }
    if !full.is_file() {
        return raw.clone();
    }
    let mut out = raw.clone();
    if display && kind == "image" && path == format!("attachments/{full_name}") && CHAT_FILE_RE.is_match(&full_name) {
        if !may_open {
            return ignored(raw);
        }
        if let Some(map) = out.as_object_mut() {
            map.remove("data_base64");
        }
        out["stored_conv_id"] = json!(conv_id);
        out["media_url"] = json!(crate::sandbox::attachment_url(conv_id, &full_name));
        return out;
    }
    match kind.as_str() {
        "image" => match plain_bytes(&full) {
            Some(bytes) => out["data_base64"] = json!(base64::engine::general_purpose::STANDARD.encode(bytes)),
            None => return raw.clone(),
        },
        "file" => match plain_bytes(&full).and_then(|bytes| String::from_utf8(bytes).ok()) {
            Some(text) => out["text"] = json!(text),
            None => return raw.clone(),
        },
        "video" => {
            let frames: Vec<Value> = raw["frames"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|fr| {
                    let rel = fr.get("path").filter(|p| crate::store::pyjson::truthy(p))?;
                    let fp: PathBuf = conv_path.join(crate::store::pyjson::pystr(rel)).components().collect();
                    if policy.denied(&fp) {
                        return None;
                    }
                    let mut frame: Map<String, Value> = fr.as_object()?.clone();
                    frame.insert("abs_path".into(), json!(fp.to_string_lossy()));
                    frame.insert("media_url".into(), json!(crate::sandbox::attachment_url(conv_id, &fp.to_string_lossy())));
                    Some(Value::Object(frame))
                })
                .collect();
            out["abs_path"] = json!(full.to_string_lossy());
            out["media_url"] = json!(crate::sandbox::attachment_url(conv_id, &full_name));
            out["frames"] = json!(frames);
        }
        _ => {}
    }
    out
}

/// Where a chat's file `name` is in `dir`: a viewed picture that was made small since
/// (`maintenance::chat_files`) is the JPEG of the same name, and old messages still link
/// to the name it had.
fn kept_as(dir: &Path, name: &str) -> PathBuf {
    let asked = dir.join(name);
    if name.starts_with("viewed_") && !asked.is_file() {
        let small = asked.with_extension("jpg");
        if small.is_file() {
            return small;
        }
    }
    asked
}

/// `resolve_chat_attachment_path`: the file behind `/chat-attachments/<chat>/<name>`.
pub fn resolve_chat_attachment(conv_id: &str, filename: &str, may_open: bool) -> Result<PathBuf, String> {
    let (cid, name) = (name_of(conv_id), name_of(filename));
    let invalid = || "Invalid attachment".to_string();
    if cid != conv_id || !CONV_ID_RE.is_match(&cid) || !CHAT_FILE_RE.is_match(&name) || !may_open {
        return Err(invalid());
    }
    let root = real_path(&chat_attachments_dir(&cid, false).ok_or_else(invalid)?);
    let target = real_path(&kept_as(&root, &name));
    if !target.starts_with(&root) {
        return Err("Path escapes chat attachments".into());
    }
    if !target.is_file() {
        return Err("Not a file".into());
    }
    Ok(target)
}

/// `save_chat_file`: a file the person hands an agent, kept in that chat's attachments.
/// ponytail: no readable copy for bundles yet (see [`persist_message_attachments`]).
pub fn save_chat_file(conv_id: &str, name: &str, raw: &[u8], policy: &IgnorePolicy) -> Value {
    let Some(dir) = chat_attachments_dir(conv_id.trim(), true) else {
        return json!({"ok": false, "error": "No chat to save the file in."});
    };
    if policy.denied_hint(name) {
        return json!({"ok": false, "error": DENIED});
    }
    let path = dir.join(format!("{}_{}", ms_now(), safe_attachment_filename(name)));
    if let Err(err) = policy.require(&path) {
        return json!({"ok": false, "error": err});
    }
    if let Err(err) = std::fs::write(&path, raw) {
        return json!({"ok": false, "error": err.to_string()});
    }
    json!({"ok": true, "name": name, "path": path.to_string_lossy(), "size_bytes": raw.len()})
}

/// `tool_captures_dir`.
pub fn tool_captures_dir() -> PathBuf {
    crate::app_data_dir().join("tool_captures")
}

/// The tool pictures kept (`tool_captures._MAX_KEEP`).
pub const KEEP_TOOL_CAPTURES: usize = 40;
const PICTURE_SUFFIXES: [&str; 5] = ["png", "jpg", "jpeg", "webp", "gif"];

/// `_prune_old_captures`: keep the newest `keep` pictures straight inside `dir`, whoever
/// saved them (a screenshot, an MCP server's image); how many went. Its subfolders and any
/// other file stay.
pub fn prune_captures(dir: &Path, keep: usize) -> usize {
    let Ok(read) = std::fs::read_dir(dir) else { return 0 };
    let is_picture = |path: &Path| path.extension().is_some_and(|ext| PICTURE_SUFFIXES.contains(&ext.to_string_lossy().to_lowercase().as_str()));
    let mut pictures: Vec<(SystemTime, PathBuf)> = read
        .flatten()
        .filter_map(|entry| {
            let meta = entry.metadata().ok().filter(|meta| meta.is_file())?;
            Some((meta.modified().ok()?, entry.path()))
        })
        .filter(|(_, path)| is_picture(path))
        .collect();
    pictures.sort();
    let extra = pictures.len().saturating_sub(keep);
    pictures.into_iter().take(extra).filter(|(_, path)| std::fs::remove_file(path).is_ok()).count()
}

/// `resolve_tool_capture_path`: the picture behind `/tool-captures/<name>`.
pub fn resolve_tool_capture(filename: &str) -> Result<PathBuf, String> {
    let name = name_of(filename);
    let last = filename.replace('\\', "/").rsplit('/').next().unwrap_or_default().to_string();
    if name.is_empty() || name != last || !CAPTURE_RE.is_match(&name) {
        return Err("Invalid capture name".into());
    }
    let root = real_path(&tool_captures_dir());
    let target = real_path(&root.join(&name));
    if !target.starts_with(&root) {
        return Err("Path escapes tool captures".into());
    }
    if !target.is_file() {
        return Err("Not a file".into());
    }
    Ok(target)
}

fn media_kind_of(name: &str) -> bool {
    MEDIA_KINDS.contains(&crate::api::file_kinds::classify(name, None)["kind"].as_str().unwrap_or_default())
}

/// `resolve_project_media_path`: the file behind `/project-media/<token>`. `resolve` is the
/// Content pane's tree-path resolver (`_sandbox_resolve`: inside the project, a workspace
/// folder, or a dropped `ext:` file).
pub fn resolve_project_media(token: &str, resolve: &dyn Fn(&str) -> Result<PathBuf, String>) -> Result<PathBuf, String> {
    let encoded = crate::tools_web::text::unquote(token);
    if encoded.trim().is_empty() {
        return Err("Empty media token".into());
    }
    let target = resolve(&encoded)?;
    if !target.is_file() {
        return Err("Not a file".into());
    }
    if !media_kind_of(&encoded) && !media_kind_of(&target.file_name().unwrap_or_default().to_string_lossy()) {
        return Err("Not a media file".into());
    }
    Ok(target)
}

/// `resolve_model_files_path`: `/model-files/<dir>/<name>`, a file inside that folder only,
/// so a model loads the textures beside it.
pub fn resolve_model_file(dir_token: &str, name_token: &str, resolve: &dyn Fn(&str) -> Result<PathBuf, String>) -> Result<PathBuf, String> {
    let encoded_dir = crate::tools_web::text::unquote(dir_token);
    let encoded_dir = encoded_dir.trim_end_matches('/');
    let filename = crate::tools_web::text::unquote(name_token);
    if encoded_dir.is_empty() || filename.is_empty() || filename.contains(['/', '\\']) || filename == "." || filename == ".." {
        return Err("Invalid model file path".into());
    }
    let target = resolve(&format!("{encoded_dir}/{filename}"))?;
    if !target.is_file() {
        return Err("Not a file".into());
    }
    let probe = resolve(&format!("{encoded_dir}/__ducky_dir_probe__"))?;
    let parent = real_path(probe.parent().unwrap_or(Path::new("")));
    if !real_path(&target).starts_with(&parent) {
        return Err("Path escapes model directory".into());
    }
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_minified_file_sent_in_a_message_gets_a_readable_copy_beside_it() {
        let conv = std::env::temp_dir().join(format!("ducky-readable-{}", crate::api::uuid4()));
        let policy = IgnorePolicy::new(vec![], vec![], false);
        let bundle = format!("var a={};\n", "1,".repeat(1500));
        let sent = [json!({"kind": "file", "name": "app.min.js", "text": bundle}), json!({"kind": "file", "name": "notes.txt", "text": "short\nlines"})];
        let (rows, failed) = persist_attachments_in(&conv, 1.0, &sent, &policy).unwrap();
        assert!(failed.is_empty());
        assert_eq!(rows[0]["readable_path"], "attachments/1000_0_app.min.js.readable.txt");
        let copy = std::fs::read_to_string(conv.join("attachments").join("1000_0_app.min.js.readable.txt")).unwrap();
        assert!(copy.lines().all(|line| line.chars().count() <= 1000) && copy.len() >= bundle.len());
        assert!(rows[1].get("readable_path").is_none(), "a plain file needs no copy");
        let _ = std::fs::remove_dir_all(conv);
    }

    #[test]
    fn a_viewed_picture_made_small_opens_under_its_old_name() {
        let dir = std::env::temp_dir().join(format!("ducky-kept-as-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["viewed_a_1.jpg", "viewed_b_1.png", "viewed_b_1.jpg", "sent.jpg"] {
            std::fs::write(dir.join(name), "x").unwrap();
        }
        assert_eq!(kept_as(&dir, "viewed_a_1.png"), dir.join("viewed_a_1.jpg"));
        assert_eq!(kept_as(&dir, "viewed_b_1.png"), dir.join("viewed_b_1.png"), "the file itself comes first");
        assert_eq!(kept_as(&dir, "viewed_c_1.png"), dir.join("viewed_c_1.png"));
        assert_eq!(kept_as(&dir, "sent.png"), dir.join("sent.png"), "only viewed copies are made small");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_sealed_attachment_gives_no_content_and_a_plain_one_its_bytes() {
        let dir = std::env::temp_dir().join(format!("ducky-media-sealed-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (sealed, plain) = (dir.join("shot.png"), dir.join("notes.txt"));
        std::fs::write(&sealed, [crate::store::sealed_file::MAGIC.as_slice(), b"\0\0\0\x02{}ciphertext".as_slice()].concat()).unwrap();
        std::fs::write(&plain, "the pelican plans").unwrap();
        let (got_sealed, got_plain) = (plain_bytes(&sealed), plain_bytes(&plain));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(got_sealed, None, "ciphertext never goes out as content");
        assert_eq!(got_plain.as_deref(), Some(b"the pelican plans".as_slice()));
    }
}
