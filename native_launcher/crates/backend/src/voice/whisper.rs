//! On-demand offline Parakeet Ultra dictation for the Windows desktop (`local_whisper.py`).
//!
//! Powered by in-process `transcribe.cpp` (ggml) running Moondream's Parakeet Ultra Q4_K_M GGUF:
//! FastConformer-TDT with built-in voice-activity segmentation, no 30-second padding and no
//! external HTTP server process. The memory-mapped model stays warm between phrases.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::Engine;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const MODEL_DIR: &str = "ultra-q4km";
const MODEL: &str = "parakeet-ultra-Q4_K_M.gguf";
const MODEL_URL: &str = "https://huggingface.co/handy-computer/parakeet-ultra-gguf/resolve/a1539be1b849ea7463b88343e5277b373d0c4ea9/parakeet-ultra-Q4_K_M.gguf";
const MODEL_SHA: &str = "c69b7a5f9071a7afd8a1818ef7ae542c386c4b01ed0cac380c19a99947646bf9";
const MODEL_BYTES: u64 = 486_280_096;

static INSTALL_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn folder() -> PathBuf {
    crate::app_data_dir().join("tools").join("parakeet").join(MODEL_DIR)
}

fn legacy_whisper_folder() -> PathBuf {
    crate::app_data_dir().join("tools").join("whisper")
}

#[allow(clippy::disallowed_methods)]
fn installed_at(root: &Path) -> bool {
    std::fs::metadata(root.join(MODEL)).is_ok_and(|meta| meta.len() == MODEL_BYTES)
}

pub async fn installed() -> bool {
    let root = folder();
    tokio::task::spawn_blocking(move || installed_at(&root)).await.unwrap_or(false)
}

#[cfg(windows)]
mod engine {
    use std::path::{Path, PathBuf};
    use std::sync::{LazyLock, Mutex};

    use transcribe_cpp::{Backend, Model, ModelOptions, RunOptions, Session, SessionOptions, TimestampKind};

    struct Loaded {
        path: PathBuf,
        session: Session,
    }

    static SESSION: LazyLock<Mutex<Option<Loaded>>> = LazyLock::new(|| Mutex::new(None));

    pub fn clear() {
        let mut guard = SESSION.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = None;
    }

    fn ensure_session<'a>(guard: &'a mut Option<Loaded>, model_path: &Path) -> Result<&'a mut Session, String> {
        let needs_load = guard.as_ref().is_none_or(|loaded| loaded.path != model_path);
        if needs_load {
            transcribe_cpp::disable_logging();
            let opts = ModelOptions { backend: Backend::Cpu, ..Default::default() };
            let model = Model::load_with(model_path, &opts).map_err(|error| error.to_string())?;
            let threads = std::thread::available_parallelism().map_or(4, |n| n.get() / 2).clamp(2, 8) as i32;
            let session = model
                .session_with(&SessionOptions { n_threads: threads, ..Default::default() })
                .map_err(|error| error.to_string())?;
            *guard = Some(Loaded { path: model_path.to_path_buf(), session });
        }
        Ok(&mut guard.as_mut().expect("session loaded").session)
    }

    pub fn warm(model_path: PathBuf) {
        let _ = std::panic::catch_unwind(|| {
            let mut guard = SESSION.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let _ = ensure_session(&mut guard, &model_path);
        });
    }

    pub fn transcribe_pcm(model_path: PathBuf, pcm: Vec<f32>, lang: String) -> Result<(String, String), String> {
        let mut guard = SESSION.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let session = ensure_session(&mut guard, &model_path)?;
        let mut opts = RunOptions { timestamps: TimestampKind::None, ..Default::default() };
        if !lang.is_empty() && lang != "auto" {
            opts.language = Some(lang);
        }
        let result = session.run(&pcm, &opts).map_err(|error| error.to_string())?;
        let text = result.text.trim();
        let text = if super::is_noise(text) { "" } else { text };
        Ok((text.to_string(), result.language.unwrap_or_default()))
    }
}

#[cfg(not(windows))]
mod engine {
    use std::path::PathBuf;

    pub fn clear() {}

    pub fn warm(_model_path: PathBuf) {}

    pub fn transcribe_pcm(_model_path: PathBuf, _pcm: Vec<f32>, _lang: String) -> Result<(String, String), String> {
        Err("Offline dictation requires Windows.".into())
    }
}

/// Drop the memory-mapped model handle cleanly on backend shutdown.
pub fn shutdown() {
    engine::clear();
}

/// Stream `url` into `target`, refusing anything bigger than `size` or with another SHA-256.
async fn download(client: &reqwest::Client, url: &str, target: PathBuf, size: u64, checksum: &str) -> Result<(), String> {
    let mut response = client.get(url).send().await.and_then(reqwest::Response::error_for_status).map_err(|error| error.to_string())?;
    let (chunks, inbox) = std::sync::mpsc::sync_channel::<Vec<u8>>(8);
    // The disk writes run on a blocking thread; the hash goes with them.
    #[allow(clippy::disallowed_methods)]
    let writer = tokio::task::spawn_blocking(move || -> Result<(u64, String), String> {
        let mut out = std::fs::File::create(&target).map_err(|error| error.to_string())?;
        let mut digest = Sha256::new();
        let mut total = 0u64;
        for chunk in inbox {
            total += chunk.len() as u64;
            digest.update(&chunk);
            out.write_all(&chunk).map_err(|error| error.to_string())?;
        }
        Ok((total, format!("{:x}", digest.finalize())))
    });
    let mut total = 0u64;
    let mut failure = None;
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                total += chunk.len() as u64;
                if total > size {
                    failure = Some("Unexpected download size.".to_string());
                    break;
                }
                if chunks.send(chunk.to_vec()).is_err() {
                    break;
                }
            }
            Ok(None) => break,
            Err(error) => {
                failure = Some(error.to_string());
                break;
            }
        }
    }
    drop(chunks);
    let written = writer.await.map_err(|error| error.to_string())?;
    if let Some(failure) = failure {
        return Err(failure);
    }
    let (total, digest) = written?;
    if total != size || digest != checksum {
        return Err("Download verification failed. Click Dictate to retry.".into());
    }
    Ok(())
}

/// Publish the verified model atomically and drop the legacy Whisper folder if present.
#[allow(clippy::disallowed_methods)]
fn publish(stage: &Path, root: &Path, legacy: &Path) -> Result<(), String> {
    std::fs::rename(stage.join(MODEL), root.join(MODEL)).map_err(|error| error.to_string())?;
    let _ = std::fs::remove_dir_all(legacy);
    Ok(())
}

#[allow(clippy::disallowed_methods)]
async fn install_into(root: PathBuf, legacy: PathBuf) -> Result<(), String> {
    let stage = root.parent().ok_or("no tools folder")?.join(format!(".stage-{}", crate::api::uuid4()));
    let (made_root, made_stage) = (root.clone(), stage.clone());
    tokio::task::spawn_blocking(move || std::fs::create_dir_all(&made_root).and_then(|()| std::fs::create_dir_all(&made_stage)))
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())?;
    let client = reqwest::Client::builder().connect_timeout(Duration::from_secs(45)).build().map_err(|error| error.to_string())?;
    let done = async {
        download(&client, MODEL_URL, stage.join(MODEL), MODEL_BYTES, MODEL_SHA).await?;
        let (stage, root) = (stage.clone(), root.clone());
        tokio::task::spawn_blocking(move || publish(&stage, &root, &legacy)).await.map_err(|error| error.to_string())?
    }
    .await;
    let _ = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(stage)).await;
    done
}

pub async fn install() -> Value {
    if !cfg!(windows) {
        return json!({"ok": false, "error": "Offline dictation installation requires Windows."});
    }
    let _held = INSTALL_LOCK.lock().await;
    if installed().await {
        return json!({"ok": true});
    }
    // Release any memory-mapped handle before replacing the model file.
    let _ = tokio::task::spawn_blocking(engine::clear).await;
    match install_into(folder(), legacy_whisper_folder()).await {
        Ok(()) => json!({"ok": true}),
        Err(error) => json!({"ok": false, "error": format!("Offline dictation installation failed: {error}")}),
    }
}

/// The desktop sends short mono 16-bit 16 kHz PCM phrases; anything else is refused.
pub fn check_wav(audio: &[u8]) -> Result<(), String> {
    if audio.len() < 12 || &audio[..4] != b"RIFF" || &audio[8..12] != b"WAVE" {
        return Err("file does not start with RIFF id".into());
    }
    let mut at = 12;
    while at + 8 <= audio.len() {
        let id = &audio[at..at + 4];
        let len = u32::from_le_bytes([audio[at + 4], audio[at + 5], audio[at + 6], audio[at + 7]]) as usize;
        if id == b"fmt " {
            let fmt = audio.get(at + 8..at + 24).ok_or("fmt chunk too short")?;
            if u16::from_le_bytes([fmt[0], fmt[1]]) != 1 {
                return Err("unknown format".into());
            }
            let channels = u16::from_le_bytes([fmt[2], fmt[3]]);
            let rate = u32::from_le_bytes([fmt[4], fmt[5], fmt[6], fmt[7]]);
            let width = u16::from_le_bytes([fmt[14], fmt[15]]).div_ceil(8);
            if (channels, width, rate) != (1, 2, 16000) {
                return Err("Expected mono 16 kHz PCM audio.".into());
            }
            return Ok(());
        }
        at = at.saturating_add(8).saturating_add(len).saturating_add(len & 1);
    }
    Err("fmt chunk and/or data chunk missing".into())
}

/// Validate a mono 16-bit 16 kHz PCM WAV and decode its `data` chunk to `[-1, 1]` f32 samples.
pub fn wav_to_f32(audio: &[u8]) -> Result<Vec<f32>, String> {
    check_wav(audio)?;
    let mut at = 12;
    while at + 8 <= audio.len() {
        let id = &audio[at..at + 4];
        let len = u32::from_le_bytes([audio[at + 4], audio[at + 5], audio[at + 6], audio[at + 7]]) as usize;
        let start = at + 8;
        if id == b"data" {
            let end = start.saturating_add(len).min(audio.len());
            let bytes = &audio[start..end];
            let mut out = Vec::with_capacity(bytes.len() / 2);
            for sample in bytes.chunks_exact(2) {
                out.push(f32::from(i16::from_le_bytes([sample[0], sample[1]])) / 32768.0);
            }
            return Ok(out);
        }
        at = start.saturating_add(len).saturating_add(len & 1);
    }
    Err("fmt chunk and/or data chunk missing".into())
}

/// A code (`fr`, `es`) or name; anything else is `auto`.
fn language_arg(lang: &str) -> String {
    let lang = lang.trim().to_lowercase();
    let ok = !lang.is_empty() && lang.len() <= 24 && lang.chars().all(|ch| ch.is_ascii_lowercase() || ch == ' ' || ch == '-');
    if ok { lang } else { "auto".into() }
}

/// Bracketed silence/noise markers (`[BLANK_AUDIO]`, `(music)`) are not dictation.
fn is_noise(text: &str) -> bool {
    let text = text.trim();
    text.is_empty() || (text.starts_with('[') && text.ends_with(']')) || (text.starts_with('(') && text.ends_with(')'))
}

/// Start loading the model now (on mic hover or start), so the first phrase does not wait for it.
pub fn warm() {
    let model_path = folder().join(MODEL);
    tokio::task::spawn_blocking(move || engine::warm(model_path));
}

/// `{ok, text, language}`: `lang` empty = detect; `prompt` is kept in the RPC signature for compatibility.
pub async fn transcribe(encoded: &str, lang: &str, _prompt: &str) -> Value {
    if !installed().await {
        return json!({"ok": false, "error": "Click Dictate to install offline dictation."});
    }
    match run(encoded, lang).await {
        Ok((text, language)) => json!({"ok": true, "text": text, "language": language}),
        Err(error) => json!({"ok": false, "error": format!("Local dictation failed: {error}")}),
    }
}

async fn run(encoded: &str, lang: &str) -> Result<(String, String), String> {
    if encoded.len() > 2_000_000 {
        return Err("Dictation segment is too long.".into());
    }
    let audio = base64::engine::general_purpose::STANDARD.decode(encoded).map_err(|error| error.to_string())?;
    let pcm = wav_to_f32(&audio)?;
    if pcm.is_empty() {
        return Ok((String::new(), String::new()));
    }
    let model_path = folder().join(MODEL);
    let language = language_arg(lang);
    tokio::task::spawn_blocking(move || engine::transcribe_pcm(model_path, pcm, language))
        .await
        .map_err(|error| error.to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wav(channels: u16, width: u16, rate: u32, samples: &[i16]) -> Vec<u8> {
        let data_bytes = (samples.len() * 2) as u32;
        let mut out = b"RIFF".to_vec();
        out.extend((36 + data_bytes).to_le_bytes());
        out.extend(b"WAVEfmt ");
        out.extend(16u32.to_le_bytes());
        out.extend(1u16.to_le_bytes());
        out.extend(channels.to_le_bytes());
        out.extend(rate.to_le_bytes());
        out.extend((rate * u32::from(channels * width)).to_le_bytes());
        out.extend((channels * width).to_le_bytes());
        out.extend((width * 8).to_le_bytes());
        out.extend(b"data");
        out.extend(data_bytes.to_le_bytes());
        for &s in samples {
            out.extend(s.to_le_bytes());
        }
        out
    }

    #[test]
    fn only_mono_16_bit_16_khz_pcm_passes() {
        assert_eq!(check_wav(&wav(1, 2, 16000, &[])), Ok(()));
        assert_eq!(check_wav(&wav(2, 2, 16000, &[])).unwrap_err(), "Expected mono 16 kHz PCM audio.");
        assert_eq!(check_wav(&wav(1, 2, 44100, &[])).unwrap_err(), "Expected mono 16 kHz PCM audio.");
        assert!(check_wav(b"not audio").is_err());
    }

    #[test]
    fn wav_pcm_decodes_to_normalized_f32() {
        let pcm = wav_to_f32(&wav(1, 2, 16000, &[0, 16384, -32768, 32767])).unwrap();
        assert_eq!(pcm.len(), 4);
        assert!((pcm[0] - 0.0).abs() < 1e-6);
        assert!((pcm[1] - 0.5).abs() < 1e-6);
        assert!((pcm[2] - (-1.0)).abs() < 1e-6);
        assert!((pcm[3] - (32767.0 / 32768.0)).abs() < 1e-6);
    }

    #[test]
    fn half_installed_is_not_installed() {
        let dir = std::env::temp_dir().join(format!("ducky-parakeet-{}", crate::api::uuid4()));
        assert!(!installed_at(&dir));
    }

    #[test]
    fn languages_pass_as_codes_or_names_and_junk_is_auto() {
        assert_eq!(language_arg("fr"), "fr");
        assert_eq!(language_arg(" English "), "english");
        assert_eq!(language_arg(""), "auto");
        assert_eq!(language_arg("en\" --x"), "auto");
        assert_eq!(language_arg(&"a".repeat(40)), "auto");
    }

    #[test]
    fn silence_markers_are_not_words() {
        assert!(is_noise(" [BLANK_AUDIO] "));
        assert!(is_noise("(music)"));
        assert!(is_noise(""));
        assert!(!is_noise("Bonjour (ami)"));
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires local parakeet-ultra-Q4_K_M.gguf via DUCKY_TEST_PARAKEET_MODEL and DUCKY_TEST_WAV"]
    fn real_parakeet_model_transcribes_fast() {
        let model = PathBuf::from(std::env::var("DUCKY_TEST_PARAKEET_MODEL").expect("DUCKY_TEST_PARAKEET_MODEL"));
        let wav_path = PathBuf::from(std::env::var("DUCKY_TEST_WAV").expect("DUCKY_TEST_WAV"));
        let wav_bytes = std::fs::read(&wav_path).expect("read wav");
        let pcm = wav_to_f32(&wav_bytes).expect("decode wav");
        let audio_secs = pcm.len() as f64 / 16_000.0;

        let t0 = std::time::Instant::now();
        engine::warm(model.clone());
        let load_ms = t0.elapsed().as_millis();

        let t1 = std::time::Instant::now();
        let (text, lang) = engine::transcribe_pcm(model.clone(), pcm.clone(), "fr".into()).expect("transcribe fr");
        let warm_ms = t1.elapsed().as_millis();

        let t2 = std::time::Instant::now();
        let (text_auto, _) = engine::transcribe_pcm(model, pcm, "auto".into()).expect("transcribe auto");
        let auto_ms = t2.elapsed().as_millis();

        println!("audio={audio_secs:.2}s load={load_ms}ms warm_fr={warm_ms}ms auto={auto_ms}ms lang={lang:?} text={text:?}");
        assert!(!text.is_empty(), "expected non-empty transcript");
        assert!(!text_auto.is_empty(), "expected non-empty auto transcript");
        engine::clear();
    }
}
