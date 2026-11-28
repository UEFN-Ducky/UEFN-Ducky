//! Voice for chats (`backend/voice/`, `panel_chats/voice.py`): offline read-aloud on
//! every OS ([`speech`]), Windows dictation ([`dictation`]) and local Whisper ([`whisper`]).
//!
//! [`methods`] is this area's part of the route table; [`routes`] adds the test-only probe
//! (`/__rs/voice/<what>`).
//!
//! ponytail: the LLM methods (`voice_lane_turn`, `voice_summarize_reply`,
//! `voice_transcribe_audio`, `voice_create_realtime_token`), `save_voice_lane_settings`
//! and dictation on macOS and Linux (sounddevice) stay in the Python backend.

pub mod dictation;
pub mod speech;
pub mod whisper;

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

async fn voice_whisper_installed(_api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    Ok(json!(whisper::installed().await))
}

async fn voice_whisper_install(_api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    Ok(whisper::install().await)
}

async fn voice_whisper_transcribe(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    Ok(whisper::transcribe(&text(&args, "b64_audio")).await)
}

async fn voice_lane_settings(api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    let s = crate::api::settings::load(&api).await?;
    let field = |key: &str| if crate::store::pyjson::truthy(s.get(key)) { crate::store::pyjson::pystr(s.get(key)) } else { String::new() };
    let length = field("voice_reply_length");
    Ok(json!({"voice_live_model": field("voice_live_model"), "voice_reply_length": if length.is_empty() { "short".to_string() } else { length }}))
}

async fn voice_win_stt_prewarm(_api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    Ok(dictation::prewarm().await)
}

async fn voice_win_stt_start(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    Ok(dictation::start_session(&text(&args, "lang")).await)
}

async fn voice_win_stt_poll(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    Ok(dictation::poll_session(&text(&args, "session"), int(&args, "cursor", 0), int(&args, "wait_ms", 400)).await)
}

async fn voice_win_stt_stop(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    Ok(dictation::stop_session(&text(&args, "session")).await)
}

async fn voice_win_stt_cancel(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    Ok(dictation::cancel_session(&text(&args, "session")).await)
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
        voice_lane_settings,
        voice_whisper_install,
        voice_whisper_installed,
        voice_whisper_transcribe,
        voice_win_tts_poll,
        voice_win_tts_start,
        voice_win_tts_voices_start,
    });
    out.extend(table! { Reach::Window => voice_open_windows_settings, });
    // macOS and Linux dictate through the Python backend (sounddevice + Whisper).
    if cfg!(windows) {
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
        _ => json!({"error": format!("no probe {what}")}),
    }
}

/// The test-only probe route; `lib.rs` merges it under `DUCKY_TESTS_ISOLATED_APPDATA`.
pub fn routes(_api: Arc<Api>) -> Router {
    let handler = |UrlPath(what): UrlPath<String>, Json(body): Json<Value>| async move { Json(probe(&what, &body)) };
    Router::new().route("/__rs/voice/{what}", post(handler))
}

#[cfg(test)]
mod tests {
    use super::*;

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
