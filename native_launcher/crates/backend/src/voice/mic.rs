//! Linux and macOS dictation (`backend/voice/linux_speech.py`): the same methods and events
//! as Windows dictation (started, speech_started, speech_stopped, final, error, ended).
//!
//! Neither has a dictation engine to drive, so the default mic is recorded as 16 kHz mono
//! 16-bit PCM by the system's recorder (`arecord`, `parecord`, or sox's `rec` on macOS) and
//! the take goes to the OpenAI transcription ([`super::openai`]) on stop.
//!
//! ponytail: no recorder installed means no dictation here (the Python build used PortAudio
//! through sounddevice); one take per session, capped at 10 minutes.

use std::collections::{HashMap, VecDeque};
use std::process::Stdio;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::Duration;

use base64::Engine;
use serde_json::{json, Value};
use tokio::io::AsyncReadExt;
use tokio::sync::Notify;

use crate::api::Api;

const RATE: u32 = 16_000;
const MAX_BYTES: usize = RATE as usize * 2 * 600;

/// The recorders tried in order: each writes raw s16le mono at 16 kHz to stdout.
const RECORDERS: [(&str, &[&str]); 3] = [
    ("arecord", &["-q", "-f", "S16_LE", "-r", "16000", "-c", "1", "-t", "raw"]),
    ("parecord", &["--raw", "--format=s16le", "--rate=16000", "--channels=1"]),
    ("rec", &["-q", "-t", "raw", "-r", "16000", "-c", "1", "-b", "16", "-e", "signed-integer", "-"]),
];

#[derive(Default)]
struct Events {
    seq: i64,
    list: VecDeque<(i64, Value)>,
}

struct Take {
    child: tokio::process::Child,
    pcm: Arc<Mutex<Vec<u8>>>,
}

static EVENTS: LazyLock<Mutex<Events>> = LazyLock::new(Mutex::default);
static CHANGED: LazyLock<Notify> = LazyLock::new(Notify::new);
static TAKES: LazyLock<tokio::sync::Mutex<HashMap<String, Take>>> = LazyLock::new(Default::default);

fn events() -> MutexGuard<'static, Events> {
    EVENTS.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn push(event: Value) {
    {
        let mut held = events();
        held.seq += 1;
        let seq = held.seq;
        held.list.push_back((seq, event));
        while held.list.len() > 4000 {
            held.list.pop_front();
        }
    }
    CHANGED.notify_waiters();
}

/// A 16 kHz mono 16-bit WAV of `pcm`.
pub fn wav(pcm: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(44 + pcm.len());
    let size = pcm.len() as u32;
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + size).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&RATE.to_le_bytes());
    out.extend_from_slice(&(RATE * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(pcm);
    out
}

fn recorder() -> Option<(std::path::PathBuf, &'static [&'static str])> {
    RECORDERS.iter().find_map(|(name, args)| crate::terminals::shells::which(name).map(|exe| (exe, *args)))
}

fn supported() -> bool {
    cfg!(any(target_os = "linux", target_os = "macos"))
}

fn unsupported() -> Value {
    json!({"ok": false, "code": "unsupported", "error": "Desktop dictation here is only available on Linux and macOS."})
}

pub async fn prewarm() -> Value {
    if !supported() {
        return unsupported();
    }
    match tokio::task::spawn_blocking(recorder).await.ok().flatten() {
        Some(_) => json!({"ok": true}),
        None => {
            let hint = if cfg!(target_os = "macos") { "Install sox (brew install sox)." } else { "Install alsa-utils or pulseaudio-utils." };
            json!({"ok": false, "code": "failed", "error": format!("Microphone support is missing (no recorder found). {hint}")})
        }
    }
}

/// Open the default mic; the session id and the event cursor to poll from.
pub async fn start_session(lang: &str) -> Value {
    let warm = prewarm().await;
    if warm["ok"] != true {
        return warm;
    }
    let Some((exe, args)) = tokio::task::spawn_blocking(recorder).await.ok().flatten() else { return warm };
    let started = tokio::process::Command::new(exe).args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true).spawn();
    let mut child = match started {
        Ok(child) => child,
        Err(error) => return json!({"ok": false, "code": "no_mic", "error": format!("No microphone found. Plug one in or pick it in your sound settings. ({error})")}),
    };
    let pcm = Arc::new(Mutex::new(Vec::new()));
    if let Some(mut out) = child.stdout.take() {
        let pcm = Arc::clone(&pcm);
        tokio::spawn(async move {
            let mut chunk = vec![0u8; 32 * 1024];
            while let Ok(n) = out.read(&mut chunk).await {
                if n == 0 {
                    break;
                }
                let mut held = pcm.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                if held.len() < MAX_BYTES {
                    held.extend_from_slice(&chunk[..n]);
                }
            }
        });
    }
    let sid = crate::api::uuid4().replace('-', "")[..12].to_string();
    TAKES.lock().await.insert(sid.clone(), Take { child, pcm });
    push(json!({"t": "started", "sid": sid, "lang": lang}));
    push(json!({"t": "speech_started", "sid": sid}));
    let cursor = events().seq - 2;
    json!({"ok": true, "session": sid, "cursor": cursor, "lang": lang})
}

/// Long-poll: events after `cursor` for `sid`; `active` is false once the session ended.
pub async fn poll_session(sid: &str, cursor: i64, wait_ms: i64) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(u64::try_from(wait_ms.clamp(0, 2000)).unwrap_or(0));
    loop {
        let notified = CHANGED.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let (found, next) = {
            let held = events();
            (held.list.iter().filter(|(seq, ev)| *seq > cursor && ev["sid"] == sid).map(|(_, ev)| ev.clone()).collect::<Vec<_>>(), held.seq)
        };
        if !found.is_empty() || tokio::time::Instant::now() >= deadline {
            let ended = found.iter().any(|ev| ev["t"] == "ended");
            return json!({"ok": true, "events": found, "cursor": next, "active": !ended});
        }
        let _ = tokio::time::timeout_at(deadline, notified).await;
    }
}

async fn close(sid: &str) -> Option<Vec<u8>> {
    let mut take = TAKES.lock().await.remove(sid)?;
    let _ = take.child.start_kill();
    let _ = take.child.wait().await;
    // The reader has what the pipe still held once the recorder is gone.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let pcm = take.pcm.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
    Some(pcm)
}

/// Graceful stop: the take is transcribed and arrives as a final before `ended`.
pub async fn stop_session(api: &Arc<Api>, sid: &str) -> Value {
    let Some(pcm) = close(sid).await else {
        push(json!({"t": "ended", "sid": sid, "status": "NotRunning"}));
        return json!({"ok": true});
    };
    let (api, sid) = (Arc::clone(api), sid.to_string());
    tokio::spawn(async move {
        push(json!({"t": "speech_stopped", "sid": sid}));
        if !pcm.is_empty() {
            let audio = base64::engine::general_purpose::STANDARD.encode(wav(&pcm));
            let result = super::openai::transcribe(&api, &audio, "audio/wav").await;
            let said = result["text"].as_str().unwrap_or_default().trim().to_string();
            if result["ok"] != true {
                let message = result["error"].as_str().filter(|e| !e.is_empty()).unwrap_or("Transcription failed.").to_string();
                push(json!({"t": "error", "sid": sid, "code": "failed", "message": message}));
            } else if !said.is_empty() {
                push(json!({"t": "final", "sid": sid, "text": said, "confidence": "High"}));
            }
        }
        push(json!({"t": "ended", "sid": sid, "status": "Success"}));
    });
    json!({"ok": true})
}

pub async fn cancel_session(sid: &str) -> Value {
    let _ = close(sid).await;
    push(json!({"t": "ended", "sid": sid, "status": "UserCanceled"}));
    json!({"ok": true})
}

/// Every open take ends with the backend.
pub async fn shutdown() {
    let ids: Vec<String> = TAKES.lock().await.keys().cloned().collect();
    for sid in ids {
        let _ = close(&sid).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_take_is_a_16_khz_mono_wav() {
        let out = wav(&[1, 0, 2, 0]);
        assert_eq!(out.len(), 48);
        assert!(super::super::whisper::check_wav(&out).is_ok());
    }

    #[tokio::test]
    async fn events_of_one_session_are_polled_and_end_it() {
        push(json!({"t": "ended", "sid": "mic-test", "status": "UserCanceled"}));
        let got = poll_session("mic-test", 0, 0).await;
        assert_eq!(got["active"], false);
        assert_eq!(got["events"][0]["status"], "UserCanceled");
        assert_eq!(cancel_session("nope").await, json!({"ok": true}));
    }
}
