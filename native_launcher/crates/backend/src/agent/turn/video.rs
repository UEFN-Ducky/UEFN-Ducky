//! Videos in a turn: the limits (Settings → Videos), Gemini's inline rules, the
//! request-wide media budget, and the staging folder composer uploads land in.
//!
//! The staging functions touch the disk: call them inside `spawn_blocking`.
//! Frame extraction, encoding and the ffmpeg install stay on Python's side.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, SystemTime};

use base64::Engine;
use regex::Regex;
use serde_json::{json, Value};

use crate::files::ignore::{IgnorePolicy, DENIED};

const MB: i64 = 1024 * 1024;
pub const VIDEO_MAX_MB_RANGE: (i64, i64) = (10, 200);
pub const FRAMES_PER_VIDEO_RANGE: (i64, i64) = (1, 40);
pub const MAX_IMAGES_PER_MESSAGE_RANGE: (i64, i64) = (1, 100);
pub const DEFAULT_VIDEO_MAX_MB: i64 = 100;
const AUTO_FRAMES_CAP: i64 = 20;
const DEFAULT_IMAGE_MAX: i64 = 20;
pub const GEMINI_INLINE_MAX_BYTES: i64 = 20 * MB;
pub const GEMINI_INLINE_BUDGET: i64 = 14 * MB;
const MAX_AGE: Duration = Duration::from_secs(24 * 3600);

/// `int(value)` as Python reads a setting; None when it would raise.
fn py_int(value: &Value) -> Option<i64> {
    match value {
        Value::Bool(b) => Some(i64::from(*b)),
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f.trunc() as i64)),
        // ponytail: Python also reads "1_000"; settings never hold that.
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

pub fn clamp(value: &Value, (lo, hi): (i64, i64), default: i64) -> i64 {
    py_int(value).map_or(default, |v| v.clamp(lo, hi))
}

/// Like `clamp` but 0 stays 0 (0 = Auto).
pub fn clamp_auto(value: &Value, range: (i64, i64), default: i64) -> i64 {
    match py_int(value) {
        None => default,
        Some(0) => 0,
        Some(_) => clamp(value, range, default),
    }
}

/// Images one request may carry: the model's own cap, else the provider's.
pub fn request_image_max(provider: &str, model_max_images: Option<i64>) -> i64 {
    if let Some(cap) = model_max_images.filter(|c| *c > 0) {
        return cap;
    }
    match provider.trim().to_lowercase().as_str() {
        "anthropic" => 100,
        "openai" => 500,
        "gemini" => 3000,
        _ => DEFAULT_IMAGE_MAX,
    }
}

/// `media_limits_for`: `(max_bytes, frames_per_video, max_images_per_message)` from the
/// three settings and the request's image cap.
pub fn media_limits(video_max_mb: &Value, frames_per_video: &Value, max_images: &Value, image_max: i64) -> (i64, i64, i64) {
    let mb = clamp(video_max_mb, VIDEO_MAX_MB_RANGE, DEFAULT_VIDEO_MAX_MB);
    let frames = clamp_auto(frames_per_video, FRAMES_PER_VIDEO_RANGE, 0);
    let images = clamp_auto(max_images, MAX_IMAGES_PER_MESSAGE_RANGE, 0);
    let frames = if frames == 0 { AUTO_FRAMES_CAP.min(image_max) } else { frames.min(image_max) };
    let images = if images == 0 { image_max } else { images.min(image_max) };
    (mb * MB, frames, images)
}

pub fn gemini_inline_mime(mime: &str, size_bytes: i64) -> Option<&'static str> {
    if size_bytes > GEMINI_INLINE_MAX_BYTES {
        return None;
    }
    match mime.trim().to_lowercase().as_str() {
        "video/mp4" => Some("video/mp4"),
        "video/webm" => Some("video/webm"),
        "video/quicktime" => Some("video/mov"),
        _ => None,
    }
}

/// `apply_media_budget`: mark older videos frames-only (`inline_ok` false) or `omitted`.
/// `per_message` = each user message's attachments, oldest first; the newest claims first.
/// `gemini` = the provider is Gemini and the model takes video.
pub fn apply_media_budget(per_message: &mut [Vec<Value>], gemini: bool, image_budget: i64) {
    let (mut images, mut inline_bytes) = (0i64, 0i64);
    for atts in per_message.iter_mut().rev() {
        images += atts.iter().filter(|a| a["kind"] == "image" && crate::store::pyjson::truthy(&a["data_base64"])).count() as i64;
        for att in atts.iter_mut() {
            if att["kind"] != "video" || !crate::store::pyjson::truthy(&att["file_path"]) {
                continue;
            }
            let size = att["size_bytes"].as_i64().unwrap_or(0);
            if gemini && gemini_inline_mime(att["mime"].as_str().unwrap_or(""), size).is_some() && inline_bytes + size <= GEMINI_INLINE_BUDGET {
                att["inline_ok"] = json!(true);
                inline_bytes += size;
                continue;
            }
            att["inline_ok"] = json!(false);
            let frames = att["frames"].as_array().map_or(0, Vec::len) as i64;
            if frames > 0 && images + frames <= image_budget {
                images += frames;
            } else {
                att["omitted"] = json!(true);
            }
        }
    }
}

/// [`apply_media_budget`] over a turn's history (rows as the chats store keeps them): each
/// request carries every earlier video again, so the older ones are cut to fit. Only this
/// copy changes, never the saved chat.
pub fn budget_history(history: &mut [Value], gemini: bool, image_budget: i64) {
    let has_video = |m: &Value| m["attachments"].as_array().is_some_and(|a| a.iter().any(|x| x["kind"] == "video"));
    if !history.iter().any(|m| m["role"] == "user" && has_video(m)) {
        return;
    }
    let rows: Vec<usize> = (0..history.len())
        .filter(|&i| history[i]["role"] == "user" && history[i]["attachments"].as_array().is_some_and(|a| !a.is_empty()))
        .collect();
    let mut per_message: Vec<Vec<Value>> = rows.iter().map(|&i| history[i]["attachments"].as_array().cloned().unwrap_or_default()).collect();
    apply_media_budget(&mut per_message, gemini, image_budget);
    for (i, atts) in rows.into_iter().zip(per_message) {
        history[i]["attachments"] = Value::from(atts);
    }
}

const VIDEO_MIME_EXT: &[(&str, &str)] = &[
    ("video/mp4", ".mp4"),
    ("video/webm", ".webm"),
    ("video/quicktime", ".mov"),
    ("video/x-matroska", ".mkv"),
];
static STAGED_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[0-9a-f]{32}\.(?:mp4|webm|mov|mkv)$").unwrap());
static DATA_URL_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^data:[^;]*;base64,").unwrap());

fn suffix(name: &str) -> String {
    // Python's Path.suffix: the last dot of the final part, not a leading one.
    let base = name.rsplit(['/', '\\']).next().unwrap_or("");
    match base.rfind('.') {
        Some(i) if i > 0 && i + 1 < base.len() => base[i..].to_lowercase(),
        _ => String::new(),
    }
}

pub fn normalize_video_mime(mime: &str, name: &str) -> Option<&'static str> {
    let m = mime.trim().to_lowercase();
    if let Some((known, _)) = VIDEO_MIME_EXT.iter().find(|(k, _)| *k == m) {
        return Some(known);
    }
    let ext = suffix(name);
    VIDEO_MIME_EXT.iter().find(|(_, e)| *e == ext).map(|(m, _)| *m)
}

pub fn staging_dir(app_data: &Path) -> PathBuf {
    app_data.join("video_staging")
}

#[allow(clippy::disallowed_methods)]
fn sweep(root: &Path, policy: &IgnorePolicy) {
    let Some(cutoff) = SystemTime::now().checked_sub(MAX_AGE) else { return };
    for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
        let p = entry.path();
        if policy.denied(&p) {
            continue;
        }
        if let Ok(meta) = entry.metadata() {
            if meta.is_file() && meta.modified().is_ok_and(|m| m < cutoff) {
                let _ = std::fs::remove_file(&p);
            }
        }
    }
}

/// `stage_video`: decode one upload into `video_staging/<hex>.<ext>`; Err = the chat's error text.
#[allow(clippy::disallowed_methods)]
pub fn stage_video(app_data: &Path, policy: &IgnorePolicy, name: &str, mime: &str, data_base64: &str, max_bytes: i64) -> Result<Value, String> {
    if policy.denied_hint(name) {
        return Err(DENIED.into());
    }
    let shown = crate::store::pyjson::repr(&json!(name));
    let Some(norm) = normalize_video_mime(mime, name) else {
        return Err(format!("Unsupported video format for {shown} — use MP4, WebM, MOV or MKV."));
    };
    let body = DATA_URL_RE.replace(data_base64.trim(), "");
    let raw = base64::engine::general_purpose::STANDARD.decode(body.as_bytes()).map_err(|_| format!("Could not read video {shown}."))?;
    if raw.len() as i64 > max_bytes {
        return Err(format!("Video {shown} exceeds the {}MB video limit.", max_bytes.div_euclid(MB)));
    }
    let root = staging_dir(app_data);
    policy.require(&root)?;
    std::fs::create_dir_all(&root).map_err(|e| e.to_string())?;
    sweep(&root, policy);
    let ext = VIDEO_MIME_EXT.iter().find(|(m, _)| *m == norm).map_or("", |(_, e)| *e);
    let staged_id = format!("{}{ext}", crate::api::uuid4().replace('-', ""));
    let path = root.join(&staged_id);
    policy.require(&path)?;
    std::fs::write(&path, &raw).map_err(|e| e.to_string())?;
    Ok(json!({"staged_id": staged_id, "size_bytes": raw.len(), "mime": norm}))
}

/// `resolve_staged`: the staged file for an id, its age reset so the sweep keeps it.
#[allow(clippy::disallowed_methods)]
pub fn resolve_staged(app_data: &Path, policy: &IgnorePolicy, staged_id: &str) -> Result<PathBuf, String> {
    let sid = staged_id.trim();
    let path = staging_dir(app_data).join(sid);
    policy.require(&path)?;
    if !STAGED_RE.is_match(sid) || !path.is_file() {
        return Err("The video upload expired — attach the video again.".into());
    }
    if let Ok(file) = std::fs::File::options().append(true).open(&path) {
        let _ = file.set_modified(SystemTime::now());
    }
    Ok(path)
}

/// `safe_media_path`: a client path, only when it is a regular file with an allowed suffix
/// directly in `video_staging/` or in a chat's `attachments/` folder.
pub fn safe_media_path(app_data: &Path, policy: &IgnorePolicy, path: &str, suffixes: &[&str]) -> Result<Option<PathBuf>, String> {
    if policy.denied(Path::new(path)) {
        return Err(DENIED.into());
    }
    let (Ok(target), Ok(app)) = (dunce_canonical(Path::new(path)), dunce_canonical(app_data)) else { return Ok(None) };
    let Ok(rel) = target.strip_prefix(&app) else { return Ok(None) };
    policy.require(&target)?;
    if !suffixes.contains(&suffix(&target.to_string_lossy()).as_str()) || !target.is_file() {
        return Ok(None);
    }
    let parts: Vec<_> = rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
    let in_staging = parts.len() == 2 && parts[0] == "video_staging";
    let in_chat = parts.len() >= 3 && parts[0] == "chats" && target.parent().and_then(Path::file_name).is_some_and(|n| n == "attachments");
    Ok((in_staging || in_chat).then_some(target))
}

/// `Path.resolve()` without Windows' `\\?\` prefix, so it compares with the app data path.
fn dunce_canonical(path: &Path) -> std::io::Result<PathBuf> {
    let real = std::fs::canonicalize(path)?;
    let text = real.to_string_lossy();
    Ok(text.strip_prefix(r"\\?\").map_or(real.clone(), PathBuf::from))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_and_budget() {
        assert_eq!(media_limits(&json!(null), &json!(0), &json!("7"), 100), (100 * MB, 20, 7));
        assert_eq!(gemini_inline_mime("video/quicktime", 5 * MB), Some("video/mov"));
        assert_eq!(normalize_video_mime("", "clip.MKV"), Some("video/x-matroska"));
        let mut msgs = vec![
            vec![json!({"kind": "video", "file_path": "a", "frames": [1, 2, 3]})],
            vec![json!({"kind": "video", "file_path": "b", "frames": [1, 2]})],
        ];
        apply_media_budget(&mut msgs, false, 4);
        assert_eq!(msgs[1][0]["omitted"], Value::Null);
        assert_eq!(msgs[0][0]["omitted"], json!(true));
    }

    fn clip(name: &str, frames: usize) -> Value {
        json!({"kind": "video", "name": name, "file_path": format!("/v/{name}"), "frames": vec![json!(["/f.jpg", 0.0]); frames]})
    }

    #[test]
    fn a_history_keeps_its_newest_video_and_cuts_older_ones_to_the_cap() {
        let mut history = vec![
            json!({"role": "user", "content": "a", "attachments": [clip("old.mp4", 40)]}),
            json!({"role": "assistant", "content": "seen", "attachments": [clip("not-a-person.mp4", 40)]}),
            json!({"role": "user", "content": "b", "attachments": [clip("mid.mp4", 40)]}),
            json!({"role": "user", "content": "c", "attachments": [clip("new.mp4", 40)]}),
        ];
        budget_history(&mut history, false, 100);
        assert_eq!(history[3]["attachments"][0]["omitted"], Value::Null);
        assert_eq!(history[2]["attachments"][0]["omitted"], Value::Null);
        assert_eq!(history[0]["attachments"][0]["omitted"], json!(true));
        assert_eq!(history[1]["attachments"][0].get("inline_ok"), None, "only the person's rows are budgeted");
    }

    #[test]
    fn a_history_without_videos_is_left_as_it_is() {
        let rows = vec![json!({"role": "user", "content": "a", "attachments": [{"kind": "image", "data_base64": "AAA"}]})];
        let mut history = rows.clone();
        budget_history(&mut history, false, 1);
        assert_eq!(history, rows);
    }
}
