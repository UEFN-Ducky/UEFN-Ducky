//! Video uploads, Settings → Videos and the ffmpeg install (`frontend/ui_web/panel_api_video.py`,
//! with `agent/video/ffmpeg_install.py`'s status / start_install / remove and
//! `agent/attachments.py`'s `file_text_budget`). The staging, limits and download already live
//! in `agent/turn/video.rs` and `tools_web/media.rs`; this is the panel's side of them.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use serde_json::{json, Map, Value};

use crate::agent::turn::capabilities::{model_in_cache, supports_tools};
use crate::agent::turn::media::inline_token_budget;
use crate::agent::turn::pricing::{Gateways, Models};
use crate::agent::turn::video::{self as limits, FRAMES_PER_VIDEO_RANGE, MAX_IMAGES_PER_MESSAGE_RANGE, VIDEO_MAX_MB_RANGE};
use crate::api::Api;
use crate::store::pyjson::{pystr, truthy};
use crate::tools_web::media;

const MB: i64 = 1024 * 1024;
const AUTO_FRAMES_CAP: i64 = 20;
/// `_FILE_SHARE_OF_CONTEXT`: what the files in one message may fill of the window.
const FILE_SHARE_OF_CONTEXT: f64 = 0.75;

type Out = Result<Value, String>;

fn text(args: &Map<String, Value>, name: &str) -> String {
    args.get(name).filter(|v| truthy(v)).map(pystr).unwrap_or_default()
}

fn field(doc: &Map<String, Value>, name: &str) -> String {
    doc.get(name).filter(|v| truthy(v)).map(pystr).unwrap_or_default()
}

async fn settings(api: &Api) -> Result<Map<String, Value>, String> {
    api.repos.settings().await.map_err(|e| e.0)?.load_fields().await.map_err(|e| e.0)
}

fn setting<'a>(s: &'a Map<String, Value>, name: &str) -> &'a Value {
    s.get(name).unwrap_or(&Value::Null)
}

// ----------------------------------------------------------------------------- ffmpeg

/// `_state`: (state, progress, error) of the install this process started.
static STATE: Mutex<(&'static str, f64, String)> = Mutex::new(("missing", 0.0, String::new()));
static INSTALLING: AtomicBool = AtomicBool::new(false);

fn set(state: &'static str, progress: f64, error: String) {
    *STATE.lock().unwrap_or_else(PoisonError::into_inner) = (state, progress, error);
}

fn tools_root() -> PathBuf {
    crate::app_data_dir().join("tools").join("ffmpeg")
}

/// `ffmpeg_install.status()`.
pub async fn ffmpeg_status() -> Value {
    if let Some((ffmpeg, _)) = media::blocking(media::binaries).await.ok().flatten() {
        // `bundled_dir() is not None`: a copy found outside the app data install is the bundled one.
        let bundled = !ffmpeg.starts_with(tools_root());
        return json!({"state": "ready", "progress": 1.0, "error": "", "version": media::FFMPEG_VERSION, "bundled": bundled});
    }
    let (mut state, mut progress, mut error) = STATE.lock().unwrap_or_else(PoisonError::into_inner).clone();
    if state == "ready" {
        // Removed from disk underneath us.
        (state, progress, error) = ("missing", 0.0, String::new());
    }
    json!({"state": state, "progress": progress, "error": error, "version": media::FFMPEG_VERSION, "bundled": false})
}

/// `start_install`: a background install when none is there or running; the status.
/// ponytail: `media::ensure_installed` reports no download progress, so it reads 0 until done.
pub async fn install() -> Value {
    if media::blocking(media::binaries).await.ok().flatten().is_some() {
        return ffmpeg_status().await;
    }
    if !INSTALLING.swap(true, Ordering::SeqCst) {
        set("installing", 0.0, String::new());
        tokio::spawn(async {
            match media::ensure_installed().await {
                Ok(_) => set("ready", 1.0, String::new()),
                Err(error) => set("error", 0.0, error),
            }
            INSTALLING.store(false, Ordering::SeqCst);
        });
    }
    ffmpeg_status().await
}

/// `remove`: the app data install only, after a running install ends; the bundled copy stays.
pub async fn remove() -> Value {
    while INSTALLING.load(Ordering::SeqCst) {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let _ = media::blocking(|| std::fs::remove_dir_all(tools_root())).await;
    set("missing", 0.0, String::new());
    ffmpeg_status().await
}

// ----------------------------------------------------------------------------- limits

/// `request_image_max(provider, model)`: the listed model's own cap, else the provider's.
fn image_max(models: &Models, provider: &str, model: &str) -> i64 {
    limits::request_image_max(provider, models.info(provider, model).and_then(|row| row["max_images"].as_i64()))
}

/// `file_text_budget`: the window, the cap for a model that cannot read in parts, and what one
/// message pastes whole. All 0 when the window was never listed.
/// ponytail: no coding-agent registry (plugin host) here, so an agent's `token_provider` is its id.
pub fn file_text_budget(models: &Models, agent_provider: &str, provider: &str, model: &str, coding_agent: &str) -> Value {
    let (agent, mid) = (coding_agent.trim().to_lowercase(), model.trim());
    if mid.is_empty() {
        return json!({"context_tokens": 0, "file_max_tokens": 0, "file_inline_tokens": 0});
    }
    let gateways = Gateways::default();
    let external = !agent.is_empty() && agent != "ducky";
    let ctx = if external {
        models.context_limit(mid, &agent, agent_provider)
    } else {
        models.context_limit(mid, &models.resolve_provider(mid, provider, &gateways), agent_provider)
    }
    .unwrap_or(0);
    let in_parts = external || {
        let resolved = models.resolve_provider(mid, provider, &gateways);
        let prov = if resolved.is_empty() { provider.to_string() } else { resolved }.trim().to_lowercase();
        !model_in_cache(models, &prov, mid) || supports_tools(models, &prov, mid)
    };
    json!({
        "context_tokens": ctx,
        "file_max_tokens": if in_parts { 0 } else { (ctx as f64 * FILE_SHARE_OF_CONTEXT) as i64 },
        "file_inline_tokens": if in_parts { inline_token_budget(ctx) } else { 0 },
    })
}

/// `_auto_limits`: what Auto resolves to for the chat's gateway and the composer's model.
async fn auto_limits(api: &Api, s: &Map<String, Value>, conv_id: &str, model: &str, coding_agent: &str) -> Value {
    let mut chat = Map::new();
    if !conv_id.is_empty() {
        if let (Ok(chats), Ok(who)) = (api.repos.chats().await, api.repos.who().await) {
            if let Ok(Some(Value::Object(doc))) = chats.conv_get(who, conv_id.to_string(), None, true).await {
                if !doc.get("is_group").is_some_and(truthy) {
                    chat = doc;
                }
            }
        }
    }
    let provider = field(&chat, "provider");
    let model = if model.trim().is_empty() { field(&chat, "model") } else { model.trim().to_string() };
    let agent = if coding_agent.trim().is_empty() { field(&chat, "coding_agent") } else { coding_agent.trim().to_string() };
    let models = Models::load(api).await;
    let rmax = image_max(&models, &provider, &model);
    let agent_provider = pystr(setting(s, "agent_provider")).trim().to_lowercase();
    let mut out = json!({"frames_per_video": AUTO_FRAMES_CAP.min(rmax), "max_images_per_message": rmax});
    if let (Some(out), Value::Object(budget)) = (out.as_object_mut(), file_text_budget(&models, &agent_provider, &provider, &model, &agent)) {
        out.extend(budget);
    }
    out
}

// ----------------------------------------------------------------------------- methods

pub async fn get_video_settings(api: Arc<Api>, args: Map<String, Value>) -> Out {
    let s = settings(&api).await?;
    let auto = auto_limits(&api, &s, text(&args, "conv_id").trim(), &text(&args, "model"), &text(&args, "coding_agent")).await;
    Ok(json!({
        "ok": true,
        "video_max_mb": limits::clamp(setting(&s, "video_max_mb"), VIDEO_MAX_MB_RANGE, limits::DEFAULT_VIDEO_MAX_MB),
        "video_frames_per_video": limits::clamp_auto(setting(&s, "video_frames_per_video"), FRAMES_PER_VIDEO_RANGE, 0),
        "max_images_per_message": limits::clamp_auto(setting(&s, "max_images_per_message"), MAX_IMAGES_PER_MESSAGE_RANGE, 0),
        "auto": auto,
        "ffmpeg": ffmpeg_status().await,
    }))
}

/// `_coerce_mapping(patch, label="video settings patch")`.
fn patch_of(value: Option<&Value>) -> Result<Map<String, Value>, String> {
    const LABEL: &str = "video settings patch";
    match value {
        None | Some(Value::Null) => Ok(Map::new()),
        Some(Value::Object(map)) => Ok(map.clone()),
        Some(Value::String(raw)) if raw.trim().is_empty() => Ok(Map::new()),
        Some(Value::String(raw)) => match serde_json::from_str(raw.trim()) {
            Ok(Value::Object(map)) => Ok(map),
            Ok(_) => Err(format!("{LABEL} must be a JSON object")),
            Err(e) => Err(e.to_string()),
        },
        Some(_) => Err(format!("{LABEL} must be an object")),
    }
}

pub async fn set_video_settings(api: Arc<Api>, args: Map<String, Value>) -> Out {
    let patch = patch_of(args.get("patch"))?;
    let mut new = Map::new();
    if let Some(v) = patch.get("video_max_mb") {
        new.insert("video_max_mb".into(), json!(limits::clamp(v, VIDEO_MAX_MB_RANGE, limits::DEFAULT_VIDEO_MAX_MB)));
    }
    if let Some(v) = patch.get("video_frames_per_video") {
        new.insert("video_frames_per_video".into(), json!(limits::clamp_auto(v, FRAMES_PER_VIDEO_RANGE, 0)));
    }
    if let Some(v) = patch.get("max_images_per_message") {
        new.insert("max_images_per_message".into(), json!(limits::clamp_auto(v, MAX_IMAGES_PER_MESSAGE_RANGE, 0)));
    }
    if !new.is_empty() {
        let defaults = Map::from_iter([
            ("video_max_mb".to_string(), json!(limits::DEFAULT_VIDEO_MAX_MB)),
            ("video_frames_per_video".to_string(), json!(0)),
            ("max_images_per_message".to_string(), json!(0)),
        ]);
        api.repos.settings().await.map_err(|e| e.0)?.save_fields(new, defaults, None).await.map_err(|e| e.0)?;
    }
    get_video_settings(api, Map::new()).await
}

const READY_PREP: &str = r#"{"state": "ready", "frames_done": 0, "frames_total": 0, "transcript": "skipped", "transcript_note": "", "error": "", "sendable": true}"#;

pub async fn stage_video_attachment(api: Arc<Api>, args: Map<String, Value>) -> Out {
    let s = settings(&api).await?;
    let max_bytes = limits::clamp(setting(&s, "video_max_mb"), VIDEO_MAX_MB_RANGE, limits::DEFAULT_VIDEO_MAX_MB) * MB;
    let policy = match media::policy().await {
        Ok(policy) => policy,
        Err(error) => return Ok(json!({"ok": false, "error": error})),
    };
    let (name, mime, data) = (text(&args, "name"), text(&args, "mime"), text(&args, "data_base64"));
    let staged = media::blocking(move || limits::stage_video(&crate::app_data_dir(), &policy, &name, &mime, &data, max_bytes)).await?;
    let mut out = match staged {
        Ok(Value::Object(staged)) => staged,
        Ok(_) => Map::new(),
        Err(error) => return Ok(json!({"ok": false, "error": error})),
    };
    out.insert("ok".into(), json!(true));
    out.insert("needs_ffmpeg".into(), json!(false));
    out.insert("ffmpeg".into(), ffmpeg_status().await);
    out.insert("prep".into(), serde_json::from_str(READY_PREP).unwrap_or_default());
    Ok(Value::Object(out))
}

pub async fn get_ffmpeg_status(_api: Arc<Api>, _args: Map<String, Value>) -> Out {
    Ok(ffmpeg_status().await)
}

pub async fn install_ffmpeg(_api: Arc<Api>, _args: Map<String, Value>) -> Out {
    Ok(install().await)
}

pub async fn remove_ffmpeg(_api: Arc<Api>, _args: Map<String, Value>) -> Out {
    Ok(remove().await)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_file_budget_follows_the_listed_window() {
        let models = Models::from_doc(&json!({
            "anthropic": [{"id": "claude-x", "context_limit": 200000, "supports_tools": true}],
            "openai": [{"id": "gpt-plain", "context_limit": 100000, "supports_tools": false}],
        }));
        assert_eq!(file_text_budget(&models, "", "", "", "")["context_tokens"], json!(0));
        let tools = file_text_budget(&models, "", "anthropic", "claude-x", "");
        assert_eq!((tools["context_tokens"].clone(), tools["file_max_tokens"].clone()), (json!(200000), json!(0)));
        let plain = file_text_budget(&models, "", "openai", "gpt-plain", "");
        assert_eq!((plain["file_max_tokens"].clone(), plain["file_inline_tokens"].clone()), (json!(75000), json!(0)));
    }

    #[test]
    fn a_patch_reads_as_python_coerces_it() {
        assert_eq!(patch_of(None), Ok(Map::new()));
        assert_eq!(patch_of(Some(&json!("  "))), Ok(Map::new()));
        assert_eq!(patch_of(Some(&json!("[1]"))), Err("video settings patch must be a JSON object".into()));
        assert_eq!(patch_of(Some(&json!(3))), Err("video settings patch must be an object".into()));
    }
}
