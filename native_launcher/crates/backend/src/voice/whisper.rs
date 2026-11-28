//! On-demand CPU-only Whisper Small Q8 dictation for the Windows desktop (`local_whisper.py`).
//!
//! Transcription stays a child process: `whisper-cli.exe` reads the WAV on stdin.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use base64::Engine;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const VERSION: &str = "1.9.2";
const MODEL: &str = "ggml-small-q8_0.bin";
const CLI: &str = "whisper-cli.exe";
const MODEL_URL: &str = "https://huggingface.co/ggerganov/whisper.cpp/resolve/5359861c739e955e79d9a303bcbc70fb988958b1/ggml-small-q8_0.bin";
const RUNTIME_URL: &str = "https://github.com/ggml-org/whisper.cpp/releases/download/v1.9.2/whisper-bin-x64.zip";
const MODEL_SHA: &str = "49c8fb02b65e6049d5fa6c04f81f53b867b5ec9540406812c643f177317f779f";
const RUNTIME_SHA: &str = "49dcc16de826f20bd53d44f947a1ae49dfa81f86cad67a64d80820cb192d674a";
const MODEL_BYTES: u64 = 264_464_607;
const RUNTIME_BYTES: u64 = 8_194_445;
const REQUIRED: [&str; 5] = [CLI, "whisper.dll", "ggml.dll", "ggml-base.dll", "ggml-cpu-x64.dll"];
static INSTALL_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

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

/// The runtime DLLs and CLI from `Release/` in the zip, into `stage`.
#[allow(clippy::disallowed_methods)]
fn extract(archive: &Path, stage: &Path) -> Result<(), String> {
    let file = std::fs::File::open(archive).map_err(|error| error.to_string())?;
    let mut package = zip::ZipArchive::new(file).map_err(|error| error.to_string())?;
    let mut names: Vec<String> = REQUIRED.iter().map(|name| name.to_string()).collect();
    for entry in package.file_names() {
        if entry.starts_with("Release/ggml-cpu-") && entry.ends_with(".dll") {
            let name = entry.rsplit('/').next().unwrap_or(entry).to_string();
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
    files.push(stage.join(CLI));
    files.push(stage.join(MODEL));
    for path in files {
        let name = path.file_name().ok_or("bad file name")?;
        std::fs::rename(&path, root.join(name)).map_err(|error| error.to_string())?;
    }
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
        return json!({"ok": false, "error": "Whisper Small Q8 installation requires Windows."});
    }
    let _held = INSTALL_LOCK.lock().await;
    if installed().await {
        return json!({"ok": true});
    }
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

pub async fn transcribe(encoded: &str) -> Value {
    if !installed().await {
        return json!({"ok": false, "error": "Click Dictate to install Whisper Small Q8."});
    }
    match run(encoded).await {
        Ok(text) => json!({"ok": true, "text": text}),
        Err(error) => json!({"ok": false, "error": format!("Local dictation failed: {error}")}),
    }
}

async fn run(encoded: &str) -> Result<String, String> {
    if encoded.len() > 2_000_000 {
        return Err("Dictation segment is too long.".into());
    }
    let audio = base64::engine::general_purpose::STANDARD.decode(encoded).map_err(|error| error.to_string())?;
    check_wav(&audio)?;
    let root = folder();
    let mut command = tokio::process::Command::new(root.join(CLI));
    // A named output prefix keeps CLI console text enabled even with stdin as input.
    command
        .arg("-m")
        .arg(root.join(MODEL))
        .args(["-l", "auto", "-nt", "-np", "-of", "dictation", "-f", "-"])
        .current_dir(&root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let mut child = command.spawn().map_err(|error| error.to_string())?;
    let mut stdin = child.stdin.take().ok_or("no stdin")?;
    let feed = async move {
        use tokio::io::AsyncWriteExt;
        let _ = stdin.write_all(&audio).await;
    };
    let done = async { tokio::join!(feed, child.wait_with_output()).1 };
    let output = tokio::time::timeout(Duration::from_secs(90), done)
        .await
        .map_err(|_| "Command timed out after 90 seconds".to_string())?
        .map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err(format!("whisper-cli returned non-zero exit status {}", output.status.code().unwrap_or(-1)));
    }
    String::from_utf8(output.stdout).map(|text| text.trim().to_string()).map_err(|error| error.to_string())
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
}
