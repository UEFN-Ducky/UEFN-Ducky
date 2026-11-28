//! The voice model's calls an agent tool or the live voice lane makes outside a chat turn:
//! audio transcription with the account's OpenAI key (`voice/transcription.py`:
//! `transcribe_audio`, as `web_video(transcribe=true)` sends it) and one non-streaming
//! completion from the voice model (`voice/summary.py`: `complete_voice_text`, shared by
//! spoken summaries and `voice_lane_turn`).
//!
//! The key comes from the sealed secrets table; it goes in the Authorization header only,
//! never into a log line or an error's text.
//! ponytail: Python also needs the OpenAI gateway plugin enabled and writes a usage row
//! (`log_gateway_usage`); here a saved key is what counts, as in `voice/openai.rs`.

use std::time::Duration;

use serde_json::{json, Value};

use crate::api::Api;
use crate::store::pyjson::{pystr, truthy};

const TRANSCRIBE_URL: &str = "https://api.openai.com/v1/audio/transcriptions";
const DEFAULT_MODEL: &str = "gpt-4o-mini-transcribe";
const FALLBACK_MODEL: &str = "whisper-1";
const NO_KEY: &str = "OpenAI speech needs an OpenAI key. Switch Listen to System default, or add a key under LLMs.";
/// A generic client name: no account, name or project in the request.
const CLIENT: &str = "UEFN-Ducky";

/// Where the transcription goes: OpenAI, or under the parity tests their fake on
/// 127.0.0.1 (`DUCKY_TESTS_OPENAI_ORIGIN`), so a test never reaches a real provider.
fn transcribe_url() -> String {
    let fake = std::env::var_os("DUCKY_TESTS_ISOLATED_APPDATA").and_then(|_| std::env::var("DUCKY_TESTS_OPENAI_ORIGIN").ok()).filter(|o| !o.trim().is_empty());
    fake.map_or_else(|| TRANSCRIBE_URL.to_string(), |origin| format!("{}/v1/audio/transcriptions", origin.trim().trim_end_matches('/')))
}

/// The saved OpenAI key, trimmed; the user-facing reason when there is none.
pub async fn openai_key(api: &Api) -> Result<String, String> {
    let store = api.repos.store().await.map_err(|_| NO_KEY.to_string())?;
    let key = super::secrets::get_key(store, "openai").await.ok().flatten().unwrap_or_default().trim().to_string();
    if key.is_empty() { Err(NO_KEY.into()) } else { Ok(key) }
}

/// `transcribe_audio` on raw bytes: `{ok, text, model}` or `{ok: false, error}`. The
/// default model first, `whisper-1` when OpenAI's error names the model.
pub async fn transcribe_audio(api: &Api, audio: &[u8], mime: &str) -> Value {
    let key = match openai_key(api).await {
        Ok(key) => key,
        Err(error) => return json!({"ok": false, "error": error}),
    };
    if audio.is_empty() {
        return json!({"ok": false, "error": "empty audio"});
    }
    let file_mime = Some(mime.trim()).filter(|m| !m.is_empty()).unwrap_or("audio/webm");
    let filename = format!("dictation{}", crate::voice::openai::ext_for_mime(file_mime));
    let part_mime = Some(file_mime.split(';').next().unwrap_or_default().trim()).filter(|m| !m.is_empty()).unwrap_or("audio/webm");
    let call = |model: &'static str| {
        let (key, filename) = (key.clone(), filename.clone());
        async move {
            let boundary = format!("----duckyvoice{}", crate::api::uuid4().replace('-', ""));
            let body = crate::voice::openai::multipart_body(model, &filename, part_mime, audio, &boundary);
            // Off the async workers: a new client reads the OS certificate store.
            let client = tokio::task::spawn_blocking(|| reqwest::Client::builder().timeout(Duration::from_secs(90)).user_agent(CLIENT).build())
                .await
                .map_err(|_| "OpenAI request failed: no client".to_string())?
                .map_err(|_| "OpenAI request failed: no client".to_string())?;
            let sent = client.post(transcribe_url()).bearer_auth(&key).header("Content-Type", format!("multipart/form-data; boundary={boundary}")).body(body).send().await;
            // reqwest's error text carries only the address, never a header.
            let reply = sent.map_err(|error| format!("OpenAI request failed: {}", error.without_url()))?;
            let status = reply.status();
            let text = reply.text().await.map_err(|error| format!("OpenAI request failed: {}", error.without_url()))?;
            if !status.is_success() {
                let detail: String = text.chars().take(400).collect();
                let detail = if detail.is_empty() { status.canonical_reason().unwrap_or_default().to_string() } else { detail };
                return Err(format!("OpenAI HTTP {}: {detail}", status.as_u16()));
            }
            let payload: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            let said = if payload["text"].is_null() { String::new() } else { pystr(&payload["text"]).trim().to_string() };
            if said.is_empty() { Err("Empty transcript".to_string()) } else { Ok(said) }
        }
    };
    let (text, model) = match call(DEFAULT_MODEL).await {
        Ok(text) => (text, DEFAULT_MODEL),
        Err(error) if error.to_lowercase().contains("model") => match call(FALLBACK_MODEL).await {
            Ok(text) => (text, FALLBACK_MODEL),
            Err(error) => return json!({"ok": false, "error": error}),
        },
        Err(error) => return json!({"ok": false, "error": error}),
    };
    json!({"ok": true, "text": text, "model": model})
}

/// `complete_voice_text`: one non-streaming completion from the voice model (`model`, else
/// the app's default), `{ok, text, provider, model}` or `{ok: false, error}`. For
/// `voice_lane_turn` and `voice_summarize_reply`.
///
/// The gateways (the model providers' clients) are Store plugins, so the call is the plugin
/// host's `complete` op, the same one workflow model steps send.
pub async fn complete_voice_text(system: &str, user: &str, model: &str) -> Value {
    let Some(pool) = crate::plugins::pool() else { return json!({"ok": false, "error": "voice model call failed"}) };
    let fields = json!({"model": model.trim(), "system": system, "prompt": user, "usage_agent": "voice"});
    let out = match pool.for_plugin("").call("complete", fields, Duration::from_secs(120)).await {
        Ok(out) => out,
        Err(error) => return json!({"ok": false, "error": if error.is_empty() { "voice model call failed".to_string() } else { error }}),
    };
    if out.get("ok") != Some(&Value::Bool(true)) {
        let error = out.get("error").filter(|e| truthy(e)).map(pystr).unwrap_or_else(|| "voice model call failed".into());
        return json!({"ok": false, "error": error});
    }
    let text = pystr(&out["text"]).trim().to_string();
    if out["text"].is_null() || text.is_empty() {
        return json!({"ok": false, "error": "empty voice reply"});
    }
    json!({"ok": true, "text": text, "provider": out.get("provider").cloned().unwrap_or(json!("")), "model": out.get("model").cloned().unwrap_or(json!(model.trim()))})
}
