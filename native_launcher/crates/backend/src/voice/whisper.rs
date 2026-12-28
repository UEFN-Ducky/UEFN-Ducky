//! On-demand CPU-only Whisper large-v3-turbo dictation for the Windows desktop (`local_whisper.py`).
//!
//! One warm `whisper-server.exe` on 127.0.0.1 keeps the model loaded between phrases (the
//! per-phrase CLI reloaded 260+ MB each time) and ends after [`IDLE`] without one. Silero VAD
//! inside the server trims silence.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use base64::Engine;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const VERSION: &str = "1.9.2";
const MODEL: &str = "ggml-large-v3-turbo-q5_0.bin";
const MODEL_URL: &str = "https://huggingface.co/ggerganov/whisper.cpp/resolve/5359861c739e955e79d9a303bcbc70fb988958b1/ggml-large-v3-turbo-q5_0.bin";
const MODEL_SHA: &str = "394221709cd5ad1f40c46e6031ca61bce88931e6e088c188294c6d5a55ffa7e2";
const MODEL_BYTES: u64 = 574_041_195;
/// Small Q8, the model before turbo: removed after turbo is in place.
const OLD_MODEL: &str = "ggml-small-q8_0.bin";
const VAD: &str = "ggml-silero-v5.1.2.bin";
const VAD_URL: &str = "https://huggingface.co/ggml-org/whisper-vad/resolve/9ffd54a1e1ee413ddf265af9913beaf518d1639b/ggml-silero-v5.1.2.bin";
const VAD_SHA: &str = "29940d98d42b91fbd05ce489f3ecf7c72f0a42f027e4875919a28fb4c04ea2cf";
const VAD_BYTES: u64 = 885_098;
const SERVER: &str = "whisper-server.exe";
const RUNTIME_URL: &str = "https://github.com/ggml-org/whisper.cpp/releases/download/v1.9.2/whisper-bin-x64.zip";
const RUNTIME_SHA: &str = "49dcc16de826f20bd53d44f947a1ae49dfa81f86cad67a64d80820cb192d674a";
const RUNTIME_BYTES: u64 = 8_194_445;
const REQUIRED: [&str; 6] = [SERVER, VAD, "whisper.dll", "ggml.dll", "ggml-base.dll", "ggml-cpu-x64.dll"];
/// Loading turbo from a cold disk on a slow PC.
const LOAD_TIMEOUT: Duration = Duration::from_secs(120);
/// A speech program with nothing to do this long ends and gives the model's memory back.
pub(super) const IDLE: Duration = Duration::from_secs(600);
pub(super) const DAMAGED: &str = "The speech model's file was damaged and has been removed. Click Dictate again.";
/// Earlier words sent as the prompt: keeps names, spelling and script across phrases.
const PROMPT_CHARS: usize = 400;
static INSTALL_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct Server {
    child: tokio::process::Child,
    port: u16,
    used: Instant,
}

static SERVER_SLOT: tokio::sync::Mutex<Option<Server>> = tokio::sync::Mutex::const_new(None);
static CHECKED: Checked = Checked::const_new(false);
/// Loopback only: never through a system proxy.
static LOCAL: LazyLock<reqwest::Client> = LazyLock::new(|| reqwest::Client::builder().no_proxy().build().unwrap_or_default());

fn folder() -> PathBuf {
    crate::app_data_dir().join("tools").join("whisper").join(VERSION)
}

#[allow(clippy::disallowed_methods)]
fn installed_at(root: &Path) -> bool {
    std::fs::metadata(root.join(MODEL)).is_ok_and(|meta| meta.len() == MODEL_BYTES) && REQUIRED.iter().all(|name| root.join(name).is_file())
}

pub async fn installed() -> bool {
    let root = folder();
    tokio::task::spawn_blocking(move || installed_at(&root)).await.unwrap_or(false)
}

/// Whether a model's files were read through since Ducky started.
pub(super) type Checked = tokio::sync::Mutex<bool>;

/// Before a model's first load: each file against its SHA-256. `installed` looks only at the
/// size, and a damaged file must not reach the engine.
pub(super) async fn check_once(checked: &Checked, files: Vec<(PathBuf, &'static str)>) -> Result<(), String> {
    let mut checked = checked.lock().await;
    if !*checked {
        tokio::task::spawn_blocking(move || files.iter().try_for_each(|(path, checksum)| check_file(path, checksum))).await.map_err(|error| error.to_string())??;
        *checked = true;
    }
    Ok(())
}

/// A file with another content goes, so the next dictation asks to download it again.
#[allow(clippy::disallowed_methods)]
fn check_file(path: &Path, checksum: &str) -> Result<(), String> {
    let mut digest = Sha256::new();
    std::fs::File::open(path).and_then(|mut file| std::io::copy(&mut file, &mut digest)).map_err(|error| error.to_string())?;
    if format!("{:x}", digest.finalize()) == checksum {
        return Ok(());
    }
    std::fs::remove_file(path).map_err(|error| error.to_string())?;
    Err(DAMAGED.into())
}

/// Stream `url` into `target`, refusing anything bigger than `size` or with another SHA-256.
pub(super) async fn download(client: &reqwest::Client, url: &str, target: PathBuf, size: u64, checksum: &str) -> Result<(), String> {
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

/// The runtime DLLs and the server from `Release/` in the zip, into `stage`.
#[allow(clippy::disallowed_methods)]
fn extract(archive: &Path, stage: &Path) -> Result<(), String> {
    let file = std::fs::File::open(archive).map_err(|error| error.to_string())?;
    let mut package = zip::ZipArchive::new(file).map_err(|error| error.to_string())?;
    let mut names: Vec<String> = REQUIRED.iter().filter(|name| **name != VAD).map(|name| name.to_string()).collect();
    for entry in package.file_names().flatten() {
        if entry.starts_with("Release/ggml-cpu-") && entry.ends_with(".dll") {
            let name = entry.rsplit('/').next().unwrap_or(&entry).to_string();
            if !names.contains(&name) {
                names.push(name);
            }
        }
    }
    for name in names {
        let mut src = package.by_name(&format!("Release/{name}")).map_err(|error| format!("{name}: {error}"))?;
        let mut dst = std::fs::File::create(stage.join(&name)).map_err(|error| error.to_string())?;
        std::io::copy(&mut src, &mut dst).map_err(|error| error.to_string())?;
    }
    Ok(())
}

/// Publish complete files only. The model is the final readiness marker.
#[allow(clippy::disallowed_methods)]
fn publish(stage: &Path, root: &Path) -> Result<(), String> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(stage)
        .map_err(|error| error.to_string())?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("dll")))
        .collect();
    files.push(stage.join(SERVER));
    files.push(stage.join(VAD));
    files.push(stage.join(MODEL));
    for path in files {
        let name = path.file_name().ok_or("bad file name")?;
        std::fs::rename(&path, root.join(name)).map_err(|error| error.to_string())?;
    }
    let _ = std::fs::remove_file(root.join(OLD_MODEL));
    Ok(())
}

#[allow(clippy::disallowed_methods)]
async fn install_into(root: PathBuf) -> Result<(), String> {
    let stage = root.parent().ok_or("no tools folder")?.join(format!(".stage-{}", crate::api::uuid4()));
    let (made_root, made_stage) = (root.clone(), stage.clone());
    tokio::task::spawn_blocking(move || std::fs::create_dir_all(&made_root).and_then(|()| std::fs::create_dir_all(&made_stage)))
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())?;
    let client = reqwest::Client::builder().connect_timeout(Duration::from_secs(45)).build().map_err(|error| error.to_string())?;
    let done = async {
        let archive = stage.join("runtime.zip");
        download(&client, RUNTIME_URL, archive.clone(), RUNTIME_BYTES, RUNTIME_SHA).await?;
        download(&client, VAD_URL, stage.join(VAD), VAD_BYTES, VAD_SHA).await?;
        download(&client, MODEL_URL, stage.join(MODEL), MODEL_BYTES, MODEL_SHA).await?;
        let (stage, root) = (stage.clone(), root.clone());
        tokio::task::spawn_blocking(move || extract(&archive, &stage).and_then(|()| publish(&stage, &root))).await.map_err(|error| error.to_string())?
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
    // A running server holds the old files open.
    *SERVER_SLOT.lock().await = None;
    match install_into(folder()).await {
        Ok(()) => json!({"ok": true}),
        Err(error) => json!({"ok": false, "error": format!("Whisper installation failed: {error}")}),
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
        at += 8 + len + (len & 1);
    }
    Err("fmt chunk and/or data chunk missing".into())
}

/// A code (`es`) or Whisper's full name (`english`, `haitian creole`); anything else is `auto`.
pub(super) fn language_arg(lang: &str) -> String {
    let lang = lang.trim().to_lowercase();
    let ok = !lang.is_empty() && lang.len() <= 24 && lang.chars().all(|ch| ch.is_ascii_lowercase() || ch == ' ' || ch == '-');
    if ok { lang } else { "auto".into() }
}

/// The last `PROMPT_CHARS` characters of what was already said.
fn prompt_tail(prompt: &str) -> String {
    let chars: Vec<char> = prompt.trim().chars().collect();
    chars[chars.len().saturating_sub(PROMPT_CHARS)..].iter().collect()
}

/// Whisper's words for silence or noise (`[BLANK_AUDIO]`, `(music)`) are not dictation.
pub(super) fn is_noise(text: &str) -> bool {
    let text = text.trim();
    text.is_empty() || (text.starts_with('[') && text.ends_with(']')) || (text.starts_with('(') && text.ends_with(')'))
}

fn multipart(boundary: &str, audio: &[u8], fields: &[(&str, &str)]) -> Vec<u8> {
    let mut body = Vec::with_capacity(audio.len() + 1024);
    for (name, value) in fields {
        body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n").as_bytes());
    }
    body.extend_from_slice(
        format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"dictation.wav\"\r\nContent-Type: audio/wav\r\n\r\n").as_bytes(),
    );
    body.extend_from_slice(audio);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    body
}

/// The warm server's port, starting it (and waiting for the model) when it is not running.
async fn server_port() -> Result<u16, String> {
    let mut slot = SERVER_SLOT.lock().await;
    if let Some(server) = slot.as_mut() {
        if matches!(server.child.try_wait(), Ok(None)) {
            server.used = Instant::now();
            return Ok(server.port);
        }
    }
    *slot = None;
    let root = folder();
    check_once(&CHECKED, vec![(root.join(MODEL), MODEL_SHA), (root.join(VAD), VAD_SHA)]).await?;
    let port = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.and_then(|probe| probe.local_addr()).map_err(|error| error.to_string())?.port();
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get() / 2).clamp(2, 8);
    let mut command = tokio::process::Command::new(root.join(SERVER));
    command
        .arg("-m")
        .arg(root.join(MODEL))
        .arg("--vad")
        .arg("-vm")
        .arg(root.join(VAD))
        .args(["--host", "127.0.0.1", "--port", &port.to_string(), "-t", &threads.to_string(), "-sns", "-nlp"])
        .current_dir(&root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let mut child = command.spawn().map_err(|error| error.to_string())?;
    crate::agent::cli::exec::die_with_backend(&child);
    let health = format!("http://127.0.0.1:{port}/health");
    let deadline = Instant::now() + LOAD_TIMEOUT;
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            return Err(format!("whisper-server stopped while loading ({status})"));
        }
        let ready = LOCAL.get(&health).timeout(Duration::from_secs(2)).send().await.is_ok_and(|reply| reply.status().is_success());
        if ready {
            break;
        }
        if Instant::now() >= deadline {
            return Err("Whisper took too long to load.".into()); // `child` drops: killed
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    *slot = Some(Server { child, port, used: Instant::now() });
    tokio::spawn(end_when_idle(&SERVER_SLOT, IDLE));
    Ok(port)
}

/// End the server once no phrase came for `idle`.
async fn end_when_idle(slot: &tokio::sync::Mutex<Option<Server>>, idle: Duration) {
    loop {
        let left = {
            let mut slot = slot.lock().await;
            let Some(server) = slot.as_ref() else { return };
            let left = idle.saturating_sub(server.used.elapsed());
            if left.is_zero() {
                *slot = None;
                return;
            }
            left
        };
        tokio::time::sleep(left).await;
    }
}

/// `{ok, text, language}`: `lang` empty = detect, `prompt` = the words said before this phrase.
/// An empty `encoded` only loads the model.
pub async fn transcribe(encoded: &str, lang: &str, prompt: &str) -> Value {
    if !installed().await {
        return json!({"ok": false, "error": "Click Dictate to install offline dictation."});
    }
    match run(encoded, lang, prompt).await {
        Ok((text, language)) => json!({"ok": true, "text": text, "language": language}),
        Err(error) => json!({"ok": false, "error": format!("Local dictation failed: {error}")}),
    }
}

async fn run(encoded: &str, lang: &str, prompt: &str) -> Result<(String, String), String> {
    if encoded.len() > 2_000_000 {
        return Err("Dictation segment is too long.".into());
    }
    if encoded.is_empty() {
        server_port().await?;
        return Ok(Default::default());
    }
    let audio = base64::engine::general_purpose::STANDARD.decode(encoded).map_err(|error| error.to_string())?;
    check_wav(&audio)?;
    let port = server_port().await?;
    let boundary = format!("ducky{}", crate::api::uuid4());
    let (language, prompt) = (language_arg(lang), prompt_tail(prompt));
    let mut fields = vec![("response_format", "verbose_json"), ("temperature", "0.0"), ("language", language.as_str())];
    if !prompt.is_empty() {
        fields.push(("prompt", prompt.as_str()));
    }
    let sent = LOCAL
        .post(format!("http://127.0.0.1:{port}/inference"))
        .header("Content-Type", format!("multipart/form-data; boundary={boundary}"))
        .body(multipart(&boundary, &audio, &fields))
        .timeout(Duration::from_secs(90))
        .send()
        .await;
    let reply = match sent {
        Ok(reply) => reply,
        Err(error) => {
            // A hung or dead server: the next phrase starts a fresh one.
            *SERVER_SLOT.lock().await = None;
            return Err(error.to_string());
        }
    };
    let status = reply.status();
    let raw = reply.bytes().await.map_err(|error| format!("the speech program answered, but {}", crate::mcp::unreadable(&error)))?;
    let payload: Value = serde_json::from_slice(&raw).unwrap_or(Value::Null);
    if !status.is_success() {
        return Err(payload["error"].as_str().map_or_else(|| format!("whisper-server HTTP {status}"), str::to_string));
    }
    let text = payload["text"].as_str().unwrap_or("").trim();
    let text = if is_noise(text) { "" } else { text };
    Ok((text.to_string(), payload["language"].as_str().unwrap_or("").to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wav(channels: u16, width: u16, rate: u32) -> Vec<u8> {
        let mut out = b"RIFF\0\0\0\0WAVEfmt ".to_vec();
        out.extend(16u32.to_le_bytes());
        out.extend(1u16.to_le_bytes());
        out.extend(channels.to_le_bytes());
        out.extend(rate.to_le_bytes());
        out.extend((rate * u32::from(channels * width)).to_le_bytes());
        out.extend((channels * width).to_le_bytes());
        out.extend((width * 8).to_le_bytes());
        out.extend(b"data\0\0\0\0");
        out
    }

    #[test]
    fn only_mono_16_bit_16_khz_pcm_passes() {
        assert_eq!(check_wav(&wav(1, 2, 16000)), Ok(()));
        assert_eq!(check_wav(&wav(2, 2, 16000)).unwrap_err(), "Expected mono 16 kHz PCM audio.");
        assert_eq!(check_wav(&wav(1, 2, 44100)).unwrap_err(), "Expected mono 16 kHz PCM audio.");
        assert!(check_wav(b"not audio").is_err());
    }

    #[test]
    fn half_installed_is_not_installed() {
        let dir = std::env::temp_dir().join(format!("ducky-whisper-{}", crate::api::uuid4()));
        assert!(!installed_at(&dir));
    }

    #[tokio::test]
    async fn a_damaged_model_is_refused_and_removed_before_its_first_load() {
        const ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        let file = std::env::temp_dir().join(format!("ducky-model-{}", crate::api::uuid4()));
        let check = async |checked: &Checked| check_once(checked, vec![(file.clone(), ABC)]).await;
        let checked = Checked::new(false);
        std::fs::write(&file, "abd").unwrap(); // the right size
        assert_eq!(check(&checked).await.unwrap_err(), DAMAGED);
        assert!(!file.exists(), "the next dictation asks to download it");
        std::fs::write(&file, "abc").unwrap();
        assert_eq!(check(&checked).await, Ok(()));
        std::fs::remove_file(&file).unwrap();
        assert_eq!(check(&checked).await, Ok(()), "read once per start");
    }

    #[tokio::test]
    async fn a_server_without_phrases_ends_and_a_used_one_stays() {
        let start = || {
            let child = crate::voice::parakeet::tests::helper().stdin(Stdio::piped()).stdout(Stdio::null()).kill_on_drop(true).spawn().unwrap();
            tokio::sync::Mutex::new(Some(Server { child, port: 0, used: Instant::now() }))
        };
        let quiet = start();
        tokio::time::timeout(Duration::from_secs(20), end_when_idle(&quiet, Duration::from_millis(200))).await.unwrap();
        assert!(quiet.lock().await.is_none());

        let used = start();
        let _ = tokio::time::timeout(Duration::from_millis(300), end_when_idle(&used, Duration::from_secs(60))).await;
        assert!(used.lock().await.is_some());
    }

    #[test]
    fn languages_pass_as_codes_or_names_and_junk_is_auto() {
        assert_eq!(language_arg("es"), "es");
        assert_eq!(language_arg(" English "), "english");
        assert_eq!(language_arg("haitian creole"), "haitian creole");
        assert_eq!(language_arg(""), "auto");
        assert_eq!(language_arg("en\" --x"), "auto");
        assert_eq!(language_arg(&"a".repeat(40)), "auto");
    }

    #[test]
    fn the_prompt_keeps_only_the_last_words() {
        assert_eq!(prompt_tail("  hi  "), "hi");
        let long = format!("{}こんにちは", "x".repeat(1000));
        let tail = prompt_tail(&long);
        assert_eq!(tail.chars().count(), PROMPT_CHARS);
        assert!(tail.ends_with("こんにちは"));
    }

    #[test]
    fn silence_markers_are_not_words() {
        assert!(is_noise(" [BLANK_AUDIO] "));
        assert!(is_noise("(music)"));
        assert!(is_noise(""));
        assert!(!is_noise("Hola (amigo)"));
    }

    #[test]
    fn the_form_carries_each_field_and_the_wav() {
        let body = String::from_utf8_lossy(&multipart("B", b"RIFF", &[("language", "es"), ("prompt", "hola")])).to_string();
        assert!(body.starts_with("--B\r\nContent-Disposition: form-data; name=\"language\"\r\n\r\nes\r\n"));
        assert!(body.contains("name=\"prompt\"\r\n\r\nhola\r\n"));
        assert!(body.contains("filename=\"dictation.wav\"\r\nContent-Type: audio/wav\r\n\r\nRIFF\r\n--B--\r\n"));
    }
}
