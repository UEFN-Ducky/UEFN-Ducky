//! Voice for chats (`backend/voice/`, `panel_chats/voice.py`): offline read-aloud on
//! every OS ([`speech`]), dictation (Windows' engine in [`dictation`], a recorder plus
//! OpenAI transcription elsewhere in [`mic`]), offline dictation ([`offline`] picks Parakeet
//! Ultra ([`parakeet`]) or Whisper ([`whisper`]) for each phrase), OpenAI speech ([`openai`])
//! and the live voice lane's prompts ([`lane`]).
//!
//! [`methods`] is this area's part of the route table; [`routes`] adds the test-only probe
//! (`/__rs/voice/<what>`).
//!
//! `voice_lane_turn` and `voice_summarize_reply` take one completion from the voice model
//! (`agent::providers::voice::complete_voice_text`).
//!
//! `save_voice_lane_settings` writes only `voice_live_model` and `voice_reply_length`.
//! ponytail: Python's save also re-validated and rewrote the other fields; that stays the
//! settings writer's (`api::settings`) job.

pub mod dictation;
pub mod lane;
pub mod mic;
pub mod offline;
pub mod openai;
pub mod parakeet;
pub mod speech;
pub mod tools;
pub mod whisper;

pub use tools::tools;

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use axum::extract::Path as UrlPath;
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Map, Value};

use crate::api::{Api, Method, Reach};
use speech::Speech;

type Fields = Map<String, Value>;

/// A finished job nobody polled is forgotten after this long.
const JOB_GRACE: Duration = Duration::from_secs(120);
const MAX_JOBS: usize = 128;

/// Read-aloud jobs: the UI starts one and polls it (`bridge_jobs.job_start` / `job_poll`).
static JOBS: LazyLock<Mutex<HashMap<String, Option<(Value, Instant)>>>> = LazyLock::new(Mutex::default);

fn jobs() -> MutexGuard<'static, HashMap<String, Option<(Value, Instant)>>> {
    JOBS.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn text(args: &Fields, name: &str) -> String {
    match args.get(name) {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

fn int(args: &Fields, name: &str, default: i64) -> i64 {
    match args.get(name) {
        Some(Value::String(text)) => text.trim().parse().unwrap_or(default),
        Some(value) => value.as_i64().or_else(|| value.as_f64().map(|f| f as i64)).unwrap_or(default),
        None => default,
    }
}

fn job_start(work: impl std::future::Future<Output = Value> + Send + 'static) -> Value {
    let job_id = crate::api::uuid4().replace('-', "");
    {
        let mut table = jobs();
        table.retain(|_, job| job.as_ref().is_none_or(|(_, done)| done.elapsed() < JOB_GRACE));
        if table.len() >= MAX_JOBS {
            return json!({"ok": false, "pending": false, "error": "Too many background jobs; wait for existing jobs to finish."});
        }
        table.insert(job_id.clone(), None);
    }
    let id = job_id.clone();
    tokio::spawn(async move {
        let result = work.await;
        if let Some(job) = jobs().get_mut(&id) {
            *job = Some((result, Instant::now()));
        }
    });
    json!({"ok": true, "job_id": job_id, "pending": true})
}

fn job_poll(job_id: &str) -> Value {
    let jid = job_id.trim();
    if jid.is_empty() {
        return json!({"ok": false, "error": "job_id required"});
    }
    let mut table = jobs();
    match table.get(jid) {
        None => json!({"ok": false, "error": "unknown or expired job"}),
        Some(None) => json!({"ok": true, "pending": true, "job_id": jid}),
        Some(Some(_)) => {
            let Some(Some((result, _))) = table.remove(jid) else { unreachable!() };
            let mut out = match result {
                Value::Object(fields) => fields,
                other => Map::from_iter([("ok".to_string(), json!(true)), ("result".to_string(), other)]),
            };
            out.insert("pending".into(), json!(false));
            out.insert("job_id".into(), json!(jid));
            Value::Object(out)
        }
    }
}

// ── the panel's methods ─────────────────────────────────────────────────────

async fn voice_win_tts_start(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let (said, voice) = (text(&args, "text"), text(&args, "voice_id"));
    if said.trim().is_empty() {
        return Ok(json!({"ok": false, "error": "Text is required."}));
    }
    Ok(job_start(async move { speech::engine().run(&said, &voice).await }))
}

async fn voice_win_tts_voices_start(_api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    Ok(job_start(async move { speech::engine().run("", "").await }))
}

async fn voice_win_tts_poll(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    Ok(job_poll(&text(&args, "job_id")))
}

// The `voice_whisper_*` names are from when Whisper was the only offline engine.
async fn voice_whisper_installed(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    Ok(offline::status(&text(&args, "lang")).await)
}

async fn voice_whisper_install(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    Ok(offline::install(&text(&args, "engine")).await)
}

async fn voice_whisper_transcribe(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    Ok(offline::transcribe(&text(&args, "b64_audio"), &text(&args, "lang"), &text(&args, "prompt")).await)
}

async fn voice_transcribe_audio(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let mime = Some(text(&args, "mime")).filter(|mime| !mime.is_empty()).unwrap_or_else(|| "audio/webm".into());
    Ok(openai::transcribe(&api, &text(&args, "b64_audio"), &mime).await)
}

async fn voice_create_realtime_token(api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    Ok(openai::realtime_token(&api).await)
}

async fn voice_lane_settings(api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    let s = crate::api::settings::load(&api).await?;
    let field = |key: &str| if crate::store::pyjson::truthy(s.get(key)) { crate::store::pyjson::pystr(s.get(key)) } else { String::new() };
    let length = field("voice_reply_length");
    Ok(json!({"voice_live_model": field("voice_live_model"), "voice_reply_length": if length.is_empty() { "short".to_string() } else { length }}))
}

const LANE_KEYS: [&str; 2] = ["voice_live_model", "voice_reply_length"];

/// The lane's keys in `patch`, in its order.
fn lane_keys(patch: Option<&Value>) -> Vec<String> {
    patch.and_then(Value::as_object).into_iter().flatten().map(|(key, _)| key.clone()).filter(|key| LANE_KEYS.contains(&key.as_str())).collect()
}

async fn save_voice_lane_settings(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    use crate::store::pyjson::{pystr, truthy};
    let keys = lane_keys(args.get("patch"));
    if !keys.is_empty() {
        crate::api::settings::load(&api).await?; // the first load imports the old settings file
        let patch = &args["patch"];
        let given = |key: &str| if truthy(&patch[key]) { pystr(&patch[key]) } else { String::new() };
        let mut values = Fields::new();
        for key in &keys {
            let value = match key.as_str() {
                "voice_live_model" => given(key).trim().to_string(),
                _ => Some(given(key)).filter(|v| !v.is_empty()).unwrap_or_else(|| "short".into()).trim().to_lowercase(),
            };
            values.insert(key.clone(), json!(value));
        }
        let defaults = Fields::from_iter([("voice_live_model".to_string(), json!("")), ("voice_reply_length".to_string(), json!("short"))]);
        let repo = api.repos.settings().await.map_err(|e| e.to_string())?;
        repo.save_fields(values, defaults, None).await.map_err(|e| e.to_string())?;
        api.publish(vec![json!({"type": "settings_changed", "keys": keys})]);
    }
    voice_lane_settings(api, Fields::new()).await
}

/// `voice_lane_turn`: a quick spoken answer for one live turn, or a one-line hand-off to the
/// chat's agent. Model: the one asked for, else Settings' live voice model, else the chat's.
async fn voice_lane_turn(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    use crate::store::pyjson::{pystr, truthy};
    let s = crate::api::settings::load(&api).await?;
    let field = |value: &Value| if truthy(value) { pystr(value) } else { String::new() };
    let cid = text(&args, "conv_id").trim().to_string();
    let (mut summary, mut chat_model, mut recent) = (String::new(), String::new(), Vec::new());
    if !cid.is_empty() {
        if let (Ok(chats), Ok(who)) = (api.repos.chats().await, api.repos.who().await) {
            if let Ok(Some(conv)) = chats.conv_get(who, cid.clone(), None, false).await {
                summary = field(&conv["context_summary"]);
                chat_model = field(&conv["model"]);
            }
        }
        let page = Map::from_iter([("conv_id".to_string(), json!(cid)), ("limit".to_string(), json!(8))]);
        if let Ok(Value::Array(rows)) = crate::api::chats::load_messages(Arc::clone(&api), page).await {
            recent = lane::recent_rows(&rows);
        }
    }
    let pick = [text(&args, "model"), field(s.get("voice_live_model")), chat_model].into_iter().map(|m| m.trim().to_string()).find(|m| !m.is_empty()).unwrap_or_default();
    let length = Some(field(s.get("voice_reply_length"))).filter(|l| !l.is_empty()).unwrap_or_else(|| "short".into());
    let running = args.get("agent_running").is_some_and(truthy);
    let complete = |system: String, user: String| async move { crate::agent::providers::voice::complete_voice_text(&system, &user, &pick).await };
    Ok(lane::run_voice_lane(&text(&args, "text"), &length, &summary, &recent, &text(&args, "work_status"), running, complete).await)
}

/// `voice_summarize_reply`: a short spoken summary from the voice model.
async fn voice_summarize_reply(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let model = text(&args, "model");
    let complete = |system: String, user: String| async move { crate::agent::providers::voice::complete_voice_text(&system, &user, &model).await };
    Ok(lane::summarize_for_speech(&text(&args, "assistant_text"), complete).await)
}

// Windows dictates with its own engine; macOS and Linux record and transcribe ([`mic`]).
#[cfg(windows)]
use dictation as stt;
#[cfg(not(windows))]
use mic as stt;

async fn voice_win_stt_prewarm(_api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    Ok(stt::prewarm().await)
}

async fn voice_win_stt_start(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    Ok(stt::start_session(&text(&args, "lang")).await)
}

async fn voice_win_stt_poll(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    Ok(stt::poll_session(&text(&args, "session"), int(&args, "cursor", 0), int(&args, "wait_ms", 400)).await)
}

#[cfg_attr(windows, allow(unused_variables))]
async fn voice_win_stt_stop(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    #[cfg(windows)]
    return Ok(dictation::stop_session(&text(&args, "session")).await);
    #[cfg(not(windows))]
    return Ok(mic::stop_session(&api, &text(&args, "session")).await);
}

async fn voice_win_stt_cancel(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    Ok(stt::cancel_session(&text(&args, "session")).await)
}

async fn voice_open_windows_settings(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    Ok(dictation::open_windows_settings(&text(&args, "page")).await)
}

/// This area's methods, by their names in `api_contract.json`. Dictation and the Settings
/// page are `REMOTE_DENY` (the desktop's own mic and Settings); the rest anyone may call.
pub fn methods() -> HashMap<&'static str, Method> {
    macro_rules! table {
        ($reach:expr => $($name:ident,)*) => {
            [$((stringify!($name), Method { run: |api, args| Box::pin($name(api, args)), reach: $reach }),)*]
        };
    }
    let mut out = HashMap::from(table! { Reach::Anyone =>
        voice_create_realtime_token,
        voice_lane_settings,
        save_voice_lane_settings,
        voice_lane_turn,
        voice_summarize_reply,
        voice_transcribe_audio,
        voice_whisper_install,
        voice_whisper_installed,
        voice_whisper_transcribe,
        voice_win_tts_poll,
        voice_win_tts_start,
        voice_win_tts_voices_start,
    });
    out.extend(table! { Reach::Window => voice_open_windows_settings, });
    {
        out.extend(table! { Reach::Window =>
            voice_win_stt_cancel,
            voice_win_stt_poll,
            voice_win_stt_prewarm,
            voice_win_stt_start,
            voice_win_stt_stop,
        });
    }
    out
}

/// The dictation helper quits with the backend.
pub async fn shutdown() {
    dictation::HELPER.shutdown().await;
    mic::shutdown().await;
}

/// Parsers and checks on what a test makes up.
pub fn probe(what: &str, body: &Value) -> Value {
    let field = |name: &str| body[name].as_str().unwrap_or_default().to_string();
    match what {
        "pick" => {
            let voices = body["voices"].as_array().cloned().unwrap_or_default();
            speech::pick(&voices, &field("wanted")).cloned().unwrap_or(Value::Null)
        }
        "say_voices" => json!(speech::say_voices(&field("listing"))),
        "espeak_voices" => json!(speech::espeak_voices(&field("listing"))),
        "check_wav" => {
            use base64::Engine;
            match base64::engine::general_purpose::STANDARD.decode(field("b64")) {
                Ok(audio) => match whisper::check_wav(&audio) {
                    Ok(()) => json!({"ok": true}),
                    Err(error) => json!({"ok": false, "error": error}),
                },
                Err(error) => json!({"ok": false, "error": error.to_string()}),
            }
        }
        "friendly_error" => json!(dictation::friendly_error(&field("code"), &body["raw"])),
        "settings_uri" => json!(dictation::settings_uri(&field("page"))),
        "lane_prompt" => {
            let recent: Vec<(String, String)> = body["recent"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|row| (row[0].as_str().unwrap_or_default().to_string(), row[1].as_str().unwrap_or_default().to_string()))
                .collect();
            let user = lane::build_lane_user(&field("text"), &field("summary"), &recent, &field("work_status"), body["agent_running"] == true);
            json!([lane::build_lane_system(&field("reply_length")), user])
        }
        "lane_reply" => {
            let (action, spoken) = lane::parse_lane_reply(&field("raw"), &field("reply_length"));
            json!([action, spoken])
        }
        "spoken_summary_prompt" => lane::build_spoken_summary_prompt(&field("text")).map_or(Value::Null, |(system, user)| json!([system, user])),
        "multipart" => json!(String::from_utf8_lossy(&openai::multipart_body(&field("model"), &field("filename"), &field("mime"), field("file").as_bytes(), &field("boundary")))),
        "ext_for_mime" => json!(openai::ext_for_mime(&field("mime"))),
        "realtime_body" => openai::realtime_body(),
        "recent_rows" => json!(lane::recent_rows(body["rows"].as_array().map_or(&[][..], Vec::as_slice))),
        _ => json!({"error": format!("no probe {what}")}),
    }
}

/// The test-only probe routes; `lib.rs` merges them under `DUCKY_TESTS_ISOLATED_APPDATA`.
/// `/__rs/voice/tool/{name}` runs one of [`tools()`] with `{args, identity}`.
pub fn routes(_api: Arc<Api>) -> Router {
    let handler = |UrlPath(what): UrlPath<String>, Json(body): Json<Value>| async move { Json(probe(&what, &body)) };
    let tool = |UrlPath(name): UrlPath<String>, Json(body): Json<Value>| async move {
        let run = tools().get(name.as_str()).copied();
        Json(match run {
            Some(run) => run(body["args"].clone(), body["identity"].clone()).await,
            None => json!({"error": format!("no tool {name}")}),
        })
    };
    Router::new().route("/__rs/voice/{what}", post(handler)).route("/__rs/voice/tool/{name}", post(tool))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_lanes_keys_of_a_patch_count_in_its_order() {
        let patch = json!({"voice_reply_length": "Detailed", "theme": "x", "voice_live_model": "m"});
        assert_eq!(lane_keys(Some(&patch)), ["voice_reply_length", "voice_live_model"]);
        assert!(lane_keys(Some(&json!({}))).is_empty() && lane_keys(None).is_empty());
    }

    #[test]
    fn every_method_here_is_in_the_contract() {
        for name in methods().keys() {
            assert!(crate::api::router::in_contract(name), "{name} is not in api_contract.json");
        }
    }

    #[tokio::test]
    async fn a_job_is_polled_once_then_forgotten() {
        assert_eq!(job_poll(""), json!({"ok": false, "error": "job_id required"}));
        assert_eq!(job_poll("nope"), json!({"ok": false, "error": "unknown or expired job"}));
        let started = job_start(async { json!({"ok": true, "voices": []}) });
        let id = started["job_id"].as_str().unwrap().to_string();
        let mut polled = job_poll(&id);
        for _ in 0..100 {
            if polled["pending"] == false {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
            polled = job_poll(&id);
        }
        assert_eq!(polled, json!({"ok": true, "voices": [], "pending": false, "job_id": id}));
        assert_eq!(job_poll(&id)["error"], "unknown or expired job");
    }
}
