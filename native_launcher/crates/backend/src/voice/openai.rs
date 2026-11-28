//! OpenAI speech-to-text (`backend/voice/transcription.py`): batch transcription over REST
//! and the short-lived Realtime client secret the page opens its own WebSocket with (audio
//! never passes through this process).
//!
//! ponytail: the "OpenAI gateway is enabled" check and the usage log line are the agent
//! providers' (plugin registry, usage log); here a saved OpenAI key is what counts.

use std::time::Duration;

use base64::Engine;
use serde_json::{json, Value};

use crate::api::Api;

const TRANSCRIBE_URL: &str = "https://api.openai.com/v1/audio/transcriptions";
const CLIENT_SECRETS_URL: &str = "https://api.openai.com/v1/realtime/client_secrets";
const DEFAULT_MODEL: &str = "gpt-4o-mini-transcribe";
const FALLBACK_MODEL: &str = "whisper-1";
const NO_KEY: &str = "OpenAI speech needs an OpenAI key. Switch Listen to System default, or add a key under LLMs.";

async fn openai_key(api: &Api) -> Result<String, String> {
    let store = api.repos.store().await.map_err(|_| NO_KEY.to_string())?;
    let key = crate::agent::providers::secrets::get_key(store, "openai").await.ok().flatten().unwrap_or_default();
    let key = key.trim().to_string();
    if key.is_empty() { Err(NO_KEY.into()) } else { Ok(key) }
}

/// `_ext_for_mime`.
pub fn ext_for_mime(mime: &str) -> &'static str {
    let cleaned = mime.trim().to_lowercase();
    let cleaned = if cleaned.is_empty() { "audio/webm".to_string() } else { cleaned };
    match cleaned.as_str() {
        "audio/webm" | "audio/webm;codecs=opus" => ".webm",
        "audio/ogg" | "audio/ogg;codecs=opus" => ".ogg",
        "audio/mp4" => ".mp4",
        "audio/mpeg" => ".mp3",
        "audio/wav" | "audio/x-wav" | "audio/pcm" => ".wav",
        other => match other.split(';').next().unwrap_or_default().trim() {
            "audio/flac" => ".flac",
            "audio/aac" => ".aac",
            "audio/mp3" => ".mp3",
            "video/webm" => ".webm",
            "video/mp4" => ".mp4",
            _ => ".webm",
        },
    }
}

/// `_multipart_body`: the model field, then the file.
pub fn multipart_body(model: &str, filename: &str, file_mime: &str, file: &[u8], boundary: &str) -> Vec<u8> {
    let mut out = format!("--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n{model}\r\n").into_bytes();
    out.extend(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\nContent-Type: {file_mime}\r\n\r\n").into_bytes());
    out.extend_from_slice(file);
    out.extend_from_slice(b"\r\n");
    out.extend(format!("--{boundary}--\r\n").into_bytes());
    out
}

fn client(timeout_s: u64) -> Result<reqwest::Client, String> {
    reqwest::Client::builder().timeout(Duration::from_secs(timeout_s)).build().map_err(|error| format!("OpenAI request failed: {error}"))
}

/// The JSON answer, or `OpenAI HTTP <code>: <detail>`.
async fn answer(sent: Result<reqwest::Response, reqwest::Error>) -> Result<Value, String> {
    let response = sent.map_err(|error| format!("OpenAI request failed: {error}"))?;
    let status = response.status();
    let body = response.text().await.map_err(|error| format!("OpenAI request failed: {error}"))?;
    if !status.is_success() {
        let detail: String = body.chars().take(400).collect();
        let detail = if detail.is_empty() { status.canonical_reason().unwrap_or_default().to_string() } else { detail };
        return Err(format!("OpenAI HTTP {}: {detail}", status.as_u16()));
    }
    serde_json::from_str(&body).map_err(|_| "Unexpected OpenAI response".to_string())
}

/// Transcribe a base64 audio blob (`transcribe_audio`).
pub async fn transcribe(api: &Api, b64_audio: &str, mime: &str) -> Value {
    let key = match openai_key(api).await {
        Ok(key) => key,
        Err(error) => return json!({"ok": false, "error": error}),
    };
    let raw = b64_audio.trim();
    if raw.is_empty() {
        return json!({"ok": false, "error": "empty audio"});
    }
    let audio = match base64::engine::general_purpose::STANDARD.decode(raw.split_whitespace().collect::<String>()) {
        Ok(audio) if !audio.is_empty() => audio,
        Ok(_) => return json!({"ok": false, "error": "empty audio"}),
        Err(error) => return json!({"ok": false, "error": format!("invalid base64 audio: {error}")}),
    };
    let file_mime = Some(mime.trim()).filter(|m| !m.is_empty()).unwrap_or("audio/webm");
    let filename = format!("dictation{}", ext_for_mime(file_mime));
    let part_mime = Some(file_mime.split(';').next().unwrap_or_default().trim()).filter(|m| !m.is_empty()).unwrap_or("audio/webm").to_string();
    let call = |model: &'static str| {
        let (key, filename, part_mime, audio) = (key.clone(), filename.clone(), part_mime.clone(), &audio);
        async move {
            let boundary = format!("----duckyvoice{}", crate::api::uuid4().replace('-', ""));
            let body = multipart_body(model, &filename, &part_mime, audio, &boundary);
            let sent = client(90)?.post(TRANSCRIBE_URL).bearer_auth(&key).header("Content-Type", format!("multipart/form-data; boundary={boundary}")).body(body).send().await;
            let payload = answer(sent).await?;
            let text = crate::store::pyjson::pystr(&payload["text"]).trim().to_string();
            let text = if payload["text"].is_null() { String::new() } else { text };
            if text.is_empty() { Err("Empty transcript".to_string()) } else { Ok(text) }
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

/// The Realtime session a token is made for.
pub fn realtime_body() -> Value {
    json!({
        "expires_after": {"anchor": "created_at", "seconds": 600},
        "session": {
            "type": "transcription",
            "audio": {"input": {
                "format": {"type": "audio/pcm", "rate": 24000},
                "transcription": {"model": "gpt-4o-mini-transcribe"},
                "turn_detection": {"type": "server_vad", "threshold": 0.5, "prefix_padding_ms": 300, "silence_duration_ms": 700},
            }},
        },
    })
}

/// The secret in a client_secrets answer, "" when there is none.
pub fn secret_of(payload: &Value) -> String {
    match (&payload["value"], &payload["client_secret"]) {
        (Value::String(value), _) => value.trim().to_string(),
        (_, Value::Object(secret)) => secret.get("value").filter(|v| crate::store::pyjson::truthy(v)).map(crate::store::pyjson::pystr).unwrap_or_default().trim().to_string(),
        _ => String::new(),
    }
}

/// Mint a short-lived Realtime client secret (`create_realtime_token`).
pub async fn realtime_token(api: &Api) -> Value {
    let key = match openai_key(api).await {
        Ok(key) => key,
        Err(error) => return json!({"ok": false, "error": error}),
    };
    let sent = match client(30) {
        Ok(client) => client.post(CLIENT_SECRETS_URL).bearer_auth(&key).json_body(&realtime_body()).send().await,
        Err(error) => return json!({"ok": false, "error": error}),
    };
    let payload = match answer(sent).await {
        Ok(payload) if payload.is_object() => payload,
        Ok(_) => return json!({"ok": false, "error": "Unexpected OpenAI response"}),
        Err(error) => return json!({"ok": false, "error": error}),
    };
    let value = secret_of(&payload);
    if value.is_empty() {
        return json!({"ok": false, "error": "OpenAI returned no client secret"});
    }
    json!({"ok": true, "value": value, "expires_at": payload.get("expires_at").cloned().unwrap_or(Value::Null), "ws_url": "wss://api.openai.com/v1/realtime?intent=transcription"})
}

/// A JSON body without reqwest's `json` feature.
trait JsonBody {
    fn json_body(self, body: &Value) -> Self;
}

impl JsonBody for reqwest::RequestBuilder {
    fn json_body(self, body: &Value) -> Self {
        self.header("Content-Type", "application/json").body(body.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_multipart_body_has_the_model_then_the_file() {
        let body = multipart_body("m1", "dictation.webm", "audio/webm", b"AB", "XX");
        assert_eq!(
            String::from_utf8(body).unwrap(),
            "--XX\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nm1\r\n--XX\r\nContent-Disposition: form-data; name=\"file\"; filename=\"dictation.webm\"\r\nContent-Type: audio/webm\r\n\r\nAB\r\n--XX--\r\n"
        );
    }

    #[test]
    fn mime_types_give_their_extension() {
        assert_eq!(ext_for_mime("audio/webm;codecs=opus"), ".webm");
        assert_eq!(ext_for_mime(" AUDIO/WAV "), ".wav");
        assert_eq!(ext_for_mime(""), ".webm");
        assert_eq!(ext_for_mime("audio/unknown"), ".webm");
    }

    #[test]
    fn a_secret_is_read_from_either_shape() {
        assert_eq!(secret_of(&json!({"value": " ek_1 "})), "ek_1");
        assert_eq!(secret_of(&json!({"client_secret": {"value": "ek_2"}})), "ek_2");
        assert_eq!(secret_of(&json!({})), "");
    }
}
