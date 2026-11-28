//! Offline read-aloud, one engine per platform behind [`Speech`] (`windows_tts.py`,
//! `mac_tts.py`, `linux_tts.py`). The UI plays the returned audio itself, so speech is
//! rendered to a file or a pipe, never to the speakers. Text always goes on stdin, never
//! on a command line or into a script's source.
//!
//! ponytail: Windows runs System.Speech through PowerShell, as Python does (`Needs: windows`
//! crate to call WinRT/SAPI directly); macOS uses `say` only (Python tries AVFoundation
//! through pyobjc first).

use std::future::Future;
use std::process::Stdio;
use std::sync::LazyLock;
use std::time::Duration;

use base64::Engine;
use regex::Regex;
use serde_json::{json, Value};
use tokio::io::AsyncWriteExt;

const TIMEOUT: Duration = Duration::from_secs(60);
const MAX_TEXT: usize = 12_000;
const MAX_VOICE: usize = 256;

/// One platform's speech engine.
pub trait Speech: Sync {
    /// Empty `text`: `{"ok": true, "voices": [...]}`. Otherwise the audio as
    /// `{"ok": true, "audio_base64", "mime"}`, or `{"ok": false, "error", "code"?}`.
    fn run(&self, text: &str, voice: &str) -> impl Future<Output = Value> + Send;
}

fn cut(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

fn fail(error: impl Into<String>) -> Value {
    json!({"ok": false, "error": error.into()})
}

fn missing(error: impl Into<String>) -> Value {
    json!({"ok": false, "code": "voice_missing", "error": error.into()})
}

/// `program args`, `input` on its stdin; (exit code, stdout, stderr). No window, killed on timeout.
pub async fn run_with_input(program: &str, args: &[String], input: &[u8], timeout: Duration) -> Result<(i32, Vec<u8>, Vec<u8>), String> {
    let mut command = tokio::process::Command::new(program);
    command.args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let mut child = command.spawn().map_err(|error| error.to_string())?;
    let mut stdin = child.stdin.take();
    let feed = async {
        if let Some(pipe) = stdin.as_mut() {
            let _ = pipe.write_all(input).await;
        }
        drop(stdin);
    };
    // Fed and read at once: an engine that streams audio out while it reads would fill its pipe.
    let done = async { tokio::join!(feed, child.wait_with_output()).1 };
    match tokio::time::timeout(timeout, done).await {
        Ok(Ok(out)) => Ok((out.status.code().unwrap_or(-1), out.stdout, out.stderr)),
        Ok(Err(error)) => Err(error.to_string()),
        Err(_) => Err(format!("timed out after {} seconds", timeout.as_secs())),
    }
}

/// The installed voice `wanted` names: its id or label, or a browser's label for it
/// (Chromium and WebKit add " - <language>" to the same voice).
pub fn pick<'a>(voices: &'a [Value], wanted: &str) -> Option<&'a Value> {
    let low = wanted.to_lowercase();
    let field = |v: &Value, key: &str| v[key].as_str().unwrap_or_default().to_lowercase();
    voices.iter().find(|v| low == field(v, "id") || low == field(v, "label")).or_else(|| voices.iter().find(|v| low.starts_with(&format!("{} -", field(v, "label")))))
}

pub struct WindowsSpeech;

const WINDOWS_SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
$utf8 = New-Object System.Text.UTF8Encoding $false
[Console]::InputEncoding = $utf8
[Console]::OutputEncoding = $utf8
Add-Type -AssemblyName System.Speech
$request = [Console]::In.ReadToEnd() | ConvertFrom-Json
$synth = New-Object System.Speech.Synthesis.SpeechSynthesizer
$stream = $null
try {
  $voices = @($synth.GetInstalledVoices() | Where-Object Enabled | ForEach-Object {
    @{ id = $_.VoiceInfo.Name; label = $_.VoiceInfo.Name; lang = $_.VoiceInfo.Culture.Name }
  })
  if (-not $request.text) {
    $out = @{ ok = $true; voices = $voices }
  } elseif ($voices.Count -eq 0) {
    $out = @{ ok = $false; code = 'voice_missing'; error = 'No Windows Speech voice is installed. Download a voice in Windows Speech settings.' }
  } else {
    $wanted = [string]$request.voice
    $hit = $voices | Where-Object { $_.id -eq $wanted } | Select-Object -First 1
    # Chromium labels append a language description to the same Windows voice.
    if (-not $hit -and $wanted) {
      $hit = $voices | Where-Object { $short = $_.id -replace ' Desktop$', ''; $wanted -eq $short -or $wanted.StartsWith($short + ' -') } | Select-Object -First 1
    }
    if ($wanted -and -not $hit) {
      $out = @{ ok = $false; code = 'voice_missing'; error = "Windows voice '$wanted' is not installed. Download it in Windows Speech settings." }
    } else {
      if ($hit) { $synth.SelectVoice($hit.id) }
      $stream = New-Object System.IO.MemoryStream
      $synth.SetOutputToWaveStream($stream)
      $synth.Speak([string]$request.text)
      $out = @{ ok = $true; audio_base64 = [Convert]::ToBase64String($stream.ToArray()); mime = 'audio/wav' }
    }
  }
  [Console]::Out.WriteLine(($out | ConvertTo-Json -Compress -Depth 5))
} finally {
  $synth.Dispose()
  if ($stream) { $stream.Dispose() }
}
"#;

/// A PowerShell script as `-EncodedCommand` takes it: UTF-16LE, base64.
pub fn encoded(script: &str) -> String {
    let wide: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    base64::engine::general_purpose::STANDARD.encode(wide)
}

impl Speech for WindowsSpeech {
    async fn run(&self, text: &str, voice: &str) -> Value {
        if !cfg!(windows) {
            return fail("Windows Speech is only available on Windows.");
        }
        let request = json!({"text": cut(text, MAX_TEXT), "voice": cut(voice, MAX_VOICE)}).to_string();
        let args = ["-NoLogo", "-NoProfile", "-NonInteractive", "-EncodedCommand"].iter().map(|a| a.to_string()).chain([encoded(WINDOWS_SCRIPT)]).collect::<Vec<_>>();
        match run_with_input("powershell.exe", &args, request.as_bytes(), TIMEOUT).await {
            Ok((0, out, _)) => match serde_json::from_slice::<Value>(&out) {
                Ok(result @ Value::Object(_)) => result,
                Ok(_) => fail("Invalid Windows Speech response"),
                Err(error) => fail(error.to_string()),
            },
            Ok((_, _, err)) => {
                let said = cut(String::from_utf8_lossy(&err).trim(), 400);
                fail(if said.is_empty() { "Windows Speech failed.".into() } else { said })
            }
            Err(error) => fail(if error.is_empty() { "Windows Speech failed.".into() } else { error }),
        }
    }
}

pub struct MacSay;

/// "Eddy (English (UK))  en_GB    # Hello! My name is Eddy."
static SAY_LINE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?P<name>.+?)\s+(?P<lang>[a-z]{2,3}(?:[_-]\w+)?)\s+#").expect("say line"));

pub fn say_voices(listing: &str) -> Vec<Value> {
    listing
        .lines()
        .filter_map(|line| SAY_LINE.captures(line))
        .map(|m| json!({"id": &m["name"], "label": &m["name"], "lang": m["lang"].replace('_', "-")}))
        .collect()
}

impl Speech for MacSay {
    async fn run(&self, text: &str, voice: &str) -> Value {
        if !cfg!(target_os = "macos") {
            return fail("macOS speech is only available on macOS.");
        }
        if crate::terminals::shells::which("say").is_none() {
            return missing("No macOS voice engine found.");
        }
        let (text, wanted) = (cut(text, MAX_TEXT), cut(voice, MAX_VOICE));
        let voices = match run_with_input("say", &["-v".into(), "?".into()], b"", Duration::from_secs(15)).await {
            Ok((_, out, _)) => say_voices(&String::from_utf8_lossy(&out)),
            Err(error) => return fail(error),
        };
        if text.is_empty() {
            return json!({"ok": true, "voices": voices});
        }
        let hit = if wanted.is_empty() { None } else { pick(&voices, &wanted).map(|v| v["id"].as_str().unwrap_or_default().to_string()) };
        if !wanted.is_empty() && hit.is_none() {
            return missing(format!("macOS voice '{wanted}' is not installed."));
        }
        let file = std::env::temp_dir().join(format!("ducky-tts-{}.aiff", crate::api::uuid4()));
        let mut args = vec!["-o".to_string(), file.to_string_lossy().into_owned()];
        if let Some(id) = hit {
            args.extend(["-v".into(), id]);
        }
        args.extend(["-f".into(), "-".into()]);
        let ran = run_with_input("say", &args, text.as_bytes(), TIMEOUT).await;
        let read = file.clone();
        #[allow(clippy::disallowed_methods)] // inside spawn_blocking
        let data = tokio::task::spawn_blocking(move || {
            let data = std::fs::read(&read).unwrap_or_default();
            let _ = std::fs::remove_file(&read);
            data
        })
        .await
        .unwrap_or_default();
        match ran {
            Ok((0, _, _)) if data.starts_with(b"FORM") => {
                json!({"ok": true, "audio_base64": base64::engine::general_purpose::STANDARD.encode(data), "mime": "audio/aiff"})
            }
            Ok((_, _, err)) => {
                let said = cut(String::from_utf8_lossy(&err).trim(), 400);
                fail(if said.is_empty() { "macOS speech failed.".into() } else { said })
            }
            Err(error) => fail(error),
        }
    }
}

pub struct LinuxEspeak;

const LINUX_MISSING: &str = "No offline voice engine found. Install espeak-ng (sudo apt install espeak-ng / sudo dnf install espeak-ng).";

/// Columns: Pty Language Age/Gender VoiceName File [Other Languages].
pub fn espeak_voices(listing: &str) -> Vec<Value> {
    listing
        .lines()
        .skip(1)
        .filter_map(|line| {
            let cols: Vec<&str> = line.split_whitespace().collect();
            (cols.len() >= 5).then(|| json!({"id": cols[1], "label": cols[3].replace('_', " "), "lang": cols[1]}))
        })
        .collect()
}

impl Speech for LinuxEspeak {
    async fn run(&self, text: &str, voice: &str) -> Value {
        if !cfg!(target_os = "linux") {
            return fail("Linux speech is only available on Linux.");
        }
        let Some(engine) = crate::terminals::shells::which("espeak-ng").or_else(|| crate::terminals::shells::which("espeak")) else {
            return missing(LINUX_MISSING);
        };
        let engine = engine.to_string_lossy().into_owned();
        let (text, wanted) = (cut(text, MAX_TEXT), cut(voice, MAX_VOICE));
        let voices = match run_with_input(&engine, &["--voices".into()], b"", Duration::from_secs(15)).await {
            Ok((_, out, _)) => espeak_voices(&String::from_utf8_lossy(&out)),
            Err(error) => return fail(if error.is_empty() { "Linux speech failed.".into() } else { error }),
        };
        if text.is_empty() {
            return json!({"ok": true, "voices": voices});
        }
        let mut args = vec!["--stdout".to_string()];
        if !wanted.is_empty() {
            let Some(hit) = pick(&voices, &wanted) else { return missing(format!("Linux voice '{wanted}' is not installed.")) };
            args.extend(["-v".into(), hit["id"].as_str().unwrap_or_default().to_string()]);
        }
        args.push("--stdin".into());
        match run_with_input(&engine, &args, text.as_bytes(), TIMEOUT).await {
            Ok((0, out, _)) if out.starts_with(b"RIFF") => json!({"ok": true, "audio_base64": base64::engine::general_purpose::STANDARD.encode(out), "mime": "audio/wav"}),
            Ok((_, _, err)) => {
                let said = cut(String::from_utf8_lossy(&err).trim(), 400);
                fail(if said.is_empty() { "Linux speech failed.".into() } else { said })
            }
            Err(error) => fail(if error.is_empty() { "Linux speech failed.".into() } else { error }),
        }
    }
}

/// This OS's engine.
#[cfg(windows)]
pub fn engine() -> &'static WindowsSpeech {
    &WindowsSpeech
}

#[cfg(target_os = "macos")]
pub fn engine() -> &'static MacSay {
    &MacSay
}

#[cfg(not(any(windows, target_os = "macos")))]
pub fn engine() -> &'static LinuxEspeak {
    &LinuxEspeak
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_browser_label_finds_the_same_voice() {
        let voices = [json!({"id": "en-gb", "label": "English (Great Britain)", "lang": "en-gb"})];
        assert_eq!(pick(&voices, "EN-GB").unwrap()["id"], "en-gb");
        assert_eq!(pick(&voices, "English (Great Britain) - English (United Kingdom)").unwrap()["id"], "en-gb");
        assert!(pick(&voices, "Ducky nonexistent voice").is_none());
    }

    #[test]
    fn say_and_espeak_listings_become_voices() {
        let say = say_voices("Eddy (English (UK))  en_GB    # Hello! My name is Eddy.\nnot a voice line\n");
        assert_eq!(say, vec![json!({"id": "Eddy (English (UK))", "label": "Eddy (English (UK))", "lang": "en-GB"})]);
        let espeak = espeak_voices("Pty Language       Age/Gender VoiceName          File                 Other Languages\n 5  af              --/M      Afrikaans          gmw/af\n");
        assert_eq!(espeak, vec![json!({"id": "af", "label": "Afrikaans", "lang": "af"})]);
    }

    #[test]
    fn a_script_is_encoded_as_powershell_reads_it() {
        assert_eq!(encoded("ab"), "YQBiAA==");
    }

    // test_windows_tts.py: test_installed_voice_synthesizes_real_wav (the voice list half)
    #[cfg(windows)]
    #[tokio::test]
    async fn windows_lists_its_voices_without_a_window() {
        let voices = WindowsSpeech.run("", "").await;
        assert_eq!(voices["ok"], true, "{voices}");
        let missing = WindowsSpeech.run("Read this.", "Ducky nonexistent voice").await;
        if !voices["voices"].as_array().unwrap().is_empty() {
            assert_eq!((missing["ok"].clone(), missing["code"].clone()), (json!(false), json!("voice_missing")));
        }
    }
}
