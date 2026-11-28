//! Windows dictation for the desktop panel, no API key (`windows_speech.py`).
//!
//! One warm PowerShell helper drives `Windows.Media.SpeechRecognition`: live interim words,
//! finals per phrase, the mic owned by Windows. Protocol: stdin lines `start <sid> [lang]`,
//! `stop <sid>`, `cancel <sid>`, `quit`; stdout JSON lines `{"t": ..., "sid": ...}` with t in
//! ready, started, interim, final, speech_started, speech_stopped, error, ended. The helper
//! also ends when its stdin closes, so it never outlives the backend.
//!
//! ponytail: the same PowerShell program Python runs (`Needs: windows` crate for WinRT
//! directly). Other systems' dictation (sounddevice and Whisper) stays in the Python backend.

use std::collections::VecDeque;
use std::process::Stdio;
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::ChildStdin;
use tokio::sync::Notify;
use tokio::time::Instant;

const START_TIMEOUT: Duration = Duration::from_secs(12);
const MAX_EVENTS: usize = 4000;

/// PowerShell cannot subscribe to WinRT events, so a tiny reflective C# pump builds typed
/// handlers that only enqueue; the PowerShell loop owns every WinRT call.
const SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
$utf8 = New-Object System.Text.UTF8Encoding $false
[Console]::OutputEncoding = $utf8
[Console]::InputEncoding = $utf8
Add-Type -AssemblyName System.Runtime.WindowsRuntime
Add-Type -TypeDefinition @'
using System;
using System.Collections.Concurrent;
using System.Linq.Expressions;
using System.Reflection;
public static class DuckySttPump {
  public static readonly BlockingCollection<object[]> Queue = new BlockingCollection<object[]>();
  public static void Push(string tag, object args) { Queue.Add(new object[] { tag, args }); }
  public static void Attach(object target, string eventName, string tag) {
    EventInfo ev = target.GetType().GetEvent(eventName);
    Type h = ev.EventHandlerType;
    ParameterInfo[] ps = h.GetMethod("Invoke").GetParameters();
    ParameterExpression s = Expression.Parameter(ps[0].ParameterType, "s");
    ParameterExpression a = Expression.Parameter(ps[1].ParameterType, "a");
    Expression call = Expression.Call(typeof(DuckySttPump).GetMethod("Push"), Expression.Constant(tag), Expression.Convert(a, typeof(object)));
    ev.GetAddMethod().Invoke(target, new object[] { Expression.Lambda(h, call, s, a).Compile() });
  }
  public static void StartStdinReader() {
    var t = new System.Threading.Thread(() => {
      string line;
      while ((line = Console.In.ReadLine()) != null) Push("cmd|", line);
      Push("cmd|", "quit");
    });
    t.IsBackground = true;
    t.Start();
  }
}
'@
[Windows.Media.SpeechRecognition.SpeechRecognizer,Windows.Media.SpeechRecognition,ContentType=WindowsRuntime] | Out-Null
[Windows.Globalization.Language,Windows.Globalization,ContentType=WindowsRuntime] | Out-Null
$ext = [System.WindowsRuntimeSystemExtensions].GetMethods()
$asTaskOp = ($ext | Where-Object { $_.Name -eq 'AsTask' -and $_.GetParameters().Count -eq 1 -and $_.GetParameters()[0].ParameterType.Name -eq 'IAsyncOperation`1' })[0]
$asTaskAction = ($ext | Where-Object { $_.Name -eq 'AsTask' -and $_.GetParameters().Count -eq 1 -and $_.GetParameters()[0].ParameterType.Name -eq 'IAsyncAction' })[0]
function Await-Op($op, [Type]$t) { $task = $asTaskOp.MakeGenericMethod($t).Invoke($null, @($op)); $task.Wait(-1) | Out-Null; $task.Result }
function Await-Action($op) { $task = $asTaskAction.Invoke($null, @($op)); $task.Wait(-1) | Out-Null }
function Emit($obj) { [Console]::Out.WriteLine(($obj | ConvertTo-Json -Compress)); [Console]::Out.Flush() }
function Hr($err) { $b = $err.Exception.GetBaseException(); '{0:X8}' -f $b.HResult }

$script:rec = $null
$script:sid = ''

function Drop-Rec {
  if ($null -eq $script:rec) { return }
  try { Await-Action ($script:rec.ContinuousRecognitionSession.CancelAsync()) } catch {}
  try { $script:rec.Dispose() } catch {}
  $script:rec = $null
}

function Start-Rec([string]$id, [string]$lang) {
  Drop-Rec
  $script:sid = $id
  $r = $null
  if ($lang) { try { $r = New-Object Windows.Media.SpeechRecognition.SpeechRecognizer (New-Object Windows.Globalization.Language $lang) } catch { $r = $null } }
  if ($null -eq $r) { $r = New-Object Windows.Media.SpeechRecognition.SpeechRecognizer }
  $r.ContinuousRecognitionSession.AutoStopSilenceTimeout = [TimeSpan]::FromMinutes(30)
  [DuckySttPump]::Attach($r, 'HypothesisGenerated', "hyp|$id")
  [DuckySttPump]::Attach($r, 'StateChanged', "state|$id")
  [DuckySttPump]::Attach($r.ContinuousRecognitionSession, 'ResultGenerated', "res|$id")
  [DuckySttPump]::Attach($r.ContinuousRecognitionSession, 'Completed', "done|$id")
  $c = Await-Op ($r.CompileConstraintsAsync()) ([Windows.Media.SpeechRecognition.SpeechRecognitionCompilationResult])
  if ([string]$c.Status -ne 'Success') {
    try { $r.Dispose() } catch {}
    Emit @{ t = 'error'; sid = $id; code = 'language'; message = "Windows speech can't use this language ($([string]$c.Status))." }
    return
  }
  try {
    Await-Action ($r.ContinuousRecognitionSession.StartAsync())
  } catch {
    try { $r.Dispose() } catch {}
    $hr = Hr $_
    $code = 'failed'
    if ($hr -eq '80045509') { $code = 'speech_privacy' }
    elseif ($hr -eq '80070005') { $code = 'mic_privacy' }
    Emit @{ t = 'error'; sid = $id; code = $code; hr = $hr; message = $_.Exception.GetBaseException().Message }
    return
  }
  $script:rec = $r
  Emit @{ t = 'started'; sid = $id; lang = $r.CurrentLanguage.LanguageTag }
}

[DuckySttPump]::StartStdinReader()
Emit @{ t = 'ready' }
while ($true) {
  $item = $null
  if (-not [DuckySttPump]::Queue.TryTake([ref]$item, 1000)) { continue }
  $parts = ([string]$item[0]).Split('|')
  $kind = $parts[0]
  $tag = $parts[1]
  $a = $item[1]
  try {
    if ($kind -eq 'cmd') {
      $words = ([string]$a).Trim().Split(' ')
      $verb = $words[0]
      $arg = ''
      if ($words.Count -gt 1) { $arg = $words[1] }
      if ($verb -eq 'quit') { Drop-Rec; break }
      if ($verb -eq 'start') { $lang = ''; if ($words.Count -gt 2) { $lang = $words[2] }; Start-Rec $arg $lang; continue }
      if ($arg -ne $script:sid -or $null -eq $script:rec) { Emit @{ t = 'ended'; sid = $arg; status = 'NotRunning' }; continue }
      if ($verb -eq 'stop') { try { Await-Action ($script:rec.ContinuousRecognitionSession.StopAsync()) } catch { Drop-Rec; Emit @{ t = 'ended'; sid = $arg; status = 'Stopped' } }; continue }
      if ($verb -eq 'cancel') { Drop-Rec; Emit @{ t = 'ended'; sid = $arg; status = 'UserCanceled' }; continue }
      continue
    }
    if ($tag -ne $script:sid) { continue }
    if ($kind -eq 'hyp') { Emit @{ t = 'interim'; sid = $tag; text = [string]$a.Hypothesis.Text }; continue }
    if ($kind -eq 'res') {
      $res = $a.Result
      if ([string]$res.Status -eq 'Success' -and [string]$res.Confidence -ne 'Rejected' -and ([string]$res.Text).Trim()) {
        Emit @{ t = 'final'; sid = $tag; text = [string]$res.Text; confidence = [string]$res.Confidence }
      }
      continue
    }
    if ($kind -eq 'state') {
      $st = [string]$a.State
      if ($st -eq 'SpeechDetected') { Emit @{ t = 'speech_started'; sid = $tag } }
      elseif ($st -eq 'SoundEnded') { Emit @{ t = 'speech_stopped'; sid = $tag } }
      continue
    }
    if ($kind -eq 'done') {
      $st = [string]$a.Status
      if ($null -ne $script:rec) { try { $script:rec.Dispose() } catch {}; $script:rec = $null }
      if ($st -eq 'MicrophoneUnavailable') { Emit @{ t = 'error'; sid = $tag; code = 'no_mic'; message = 'No microphone is available to Windows speech.' } }
      elseif ($st -eq 'NetworkFailure') { Emit @{ t = 'error'; sid = $tag; code = 'network'; message = "Windows speech couldn't reach the speech service. Check your internet connection." } }
      elseif ($st -eq 'AudioQualityFailure') { Emit @{ t = 'error'; sid = $tag; code = 'audio'; message = 'Windows speech could not hear the microphone clearly.' } }
      Emit @{ t = 'ended'; sid = $tag; status = $st }
      continue
    }
  } catch {
    Emit @{ t = 'error'; sid = $script:sid; code = 'failed'; hr = (Hr $_); message = $_.Exception.GetBaseException().Message }
  }
}
"#;

#[derive(Default)]
struct State {
    alive: bool,
    ready: bool,
    seq: u64,
    events: VecDeque<(u64, Value)>,
    stderr_tail: VecDeque<String>,
}

#[derive(Default)]
pub struct Helper {
    state: Mutex<State>,
    changed: Notify,
    stdin: tokio::sync::Mutex<Option<ChildStdin>>,
}

pub static HELPER: LazyLock<Helper> = LazyLock::new(Helper::default);

impl Helper {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn push(&self, event: Value) {
        let mut state = self.state();
        state.seq += 1;
        if event["t"] == "ready" {
            state.ready = true;
        }
        let seq = state.seq;
        state.events.push_back((seq, event));
        while state.events.len() > MAX_EVENTS {
            state.events.pop_front();
        }
        drop(state);
        self.changed.notify_waiters();
    }

    /// The helper running (started now when it is not).
    pub async fn ensure(&'static self) -> Result<(), String> {
        let mut stdin = self.stdin.lock().await;
        if self.state().alive && stdin.is_some() {
            return Ok(());
        }
        let mut command = tokio::process::Command::new("powershell.exe");
        command
            .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-EncodedCommand", &super::speech::encoded(SCRIPT)])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        let mut child = command.spawn().map_err(|error| error.to_string())?;
        {
            let mut state = self.state();
            state.alive = true;
            state.ready = false;
        }
        *stdin = child.stdin.take();
        if let Some(err) = child.stderr.take() {
            tokio::spawn(async move {
                let mut lines = BufReader::new(err).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if !line.trim().is_empty() {
                        let mut state = self.state();
                        state.stderr_tail.push_back(line.trim().to_string());
                        while state.stderr_tail.len() > 20 {
                            state.stderr_tail.pop_front();
                        }
                    }
                }
            });
        }
        let out = child.stdout.take();
        tokio::spawn(async move {
            if let Some(out) = out {
                let mut lines = BufReader::new(out).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let line = line.trim();
                    if !line.starts_with('{') {
                        continue;
                    }
                    if let Ok(event @ Value::Object(_)) = serde_json::from_str::<Value>(line) {
                        self.push(event);
                    }
                }
            }
            let _ = child.wait().await;
            let detail = self.state().stderr_tail.iter().cloned().collect::<Vec<_>>().join(" ");
            let detail: String = detail.trim().chars().take(400).collect();
            {
                let mut state = self.state();
                state.alive = false;
                state.ready = false;
            }
            self.push(json!({"t": "exit", "message": if detail.is_empty() { "Windows speech helper stopped".to_string() } else { detail }}));
        });
        Ok(())
    }

    pub async fn send(&'static self, line: &str) -> Result<(), String> {
        self.ensure().await?;
        let mut stdin = self.stdin.lock().await;
        let pipe = stdin.as_mut().ok_or("Windows speech helper is not running")?;
        pipe.write_all(format!("{line}\n").as_bytes()).await.map_err(|error| error.to_string())?;
        pipe.flush().await.map_err(|error| error.to_string())
    }

    pub fn cursor(&self) -> u64 {
        self.state().seq
    }

    async fn wait_ready(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            {
                let state = self.state();
                if state.ready {
                    return true;
                }
                if !state.alive {
                    return false;
                }
            }
            if tokio::time::timeout_at(deadline, changed).await.is_err() {
                return self.state().ready;
            }
        }
    }

    /// (seq, event) pairs for `sid` (and helper exits) after `cursor`; waits up to `timeout`.
    pub async fn wait_events(&self, sid: &str, cursor: u64, timeout: Duration) -> (Vec<(u64, Value)>, u64) {
        let deadline = Instant::now() + timeout;
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            {
                let state = self.state();
                let out: Vec<(u64, Value)> = state.events.iter().filter(|(seq, ev)| *seq > cursor && (ev["sid"] == sid || ev["t"] == "exit")).cloned().collect();
                if !out.is_empty() || Instant::now() >= deadline {
                    return (out, state.seq);
                }
            }
            let _ = tokio::time::timeout_at(deadline, changed).await;
        }
    }

    /// Ask the helper to quit; it also quits when its stdin closes.
    pub async fn shutdown(&self) {
        if let Some(mut pipe) = self.stdin.lock().await.take() {
            let _ = pipe.write_all(b"quit\n").await;
        }
    }
}

const FRIENDLY: [(&str, &str); 3] = [
    ("speech_privacy", "Windows speech is off. Turn on Online speech recognition in Windows Settings."),
    ("mic_privacy", "Windows blocked the microphone. Allow microphone access for desktop apps in Windows Settings."),
    ("no_mic", "No microphone found. Plug one in or pick it in Windows sound settings."),
];

/// WinRT messages carry a junk prefix: known codes get their own words.
pub fn friendly_error(code: &str, raw: &Value) -> String {
    if let Some((_, text)) = FRIENDLY.iter().find(|(known, _)| *known == code) {
        return text.to_string();
    }
    let raw = if crate::store::pyjson::truthy(raw) { crate::store::pyjson::pystr(raw) } else { String::new() };
    let text = raw.replace("The text associated with this error code could not be found.", "").split_whitespace().collect::<Vec<_>>().join(" ");
    if text.is_empty() { "Windows speech failed.".into() } else { text }
}

fn unsupported() -> Value {
    json!({"ok": false, "code": "unsupported", "error": "Windows speech is only available on Windows.", "python_only": true})
}

fn failed(error: impl Into<String>) -> Value {
    json!({"ok": false, "code": "failed", "error": error.into()})
}

pub async fn prewarm() -> Value {
    if !cfg!(windows) {
        return unsupported();
    }
    match HELPER.ensure().await {
        Ok(()) => json!({"ok": true}),
        Err(error) => failed(error),
    }
}

/// Start continuous dictation: the session id and the event cursor to poll from.
pub async fn start_session(lang: &str) -> Value {
    if !cfg!(windows) {
        return unsupported();
    }
    if let Err(error) = HELPER.ensure().await {
        return failed(error);
    }
    if !HELPER.wait_ready(START_TIMEOUT).await {
        return failed("Windows speech helper did not start.");
    }
    let sid = crate::api::uuid4().replace('-', "")[..12].to_string();
    let mut seen = HELPER.cursor();
    let tag: String = lang.chars().filter(|c| c.is_alphanumeric() || *c == '-').take(20).collect();
    if let Err(error) = HELPER.send(format!("start {sid} {tag}").trim()).await {
        return failed(error);
    }
    let deadline = Instant::now() + START_TIMEOUT;
    while Instant::now() < deadline {
        let (events, _) = HELPER.wait_events(&sid, seen, deadline - Instant::now()).await;
        for (seq, ev) in events {
            seen = seq;
            match ev["t"].as_str() {
                // Poll from here: words spoken right after start must not be skipped.
                Some("started") => return json!({"ok": true, "session": sid, "cursor": seq, "lang": ev.get("lang").cloned().unwrap_or(json!(""))}),
                Some("error") => {
                    let code = ev["code"].as_str().filter(|code| !code.is_empty()).unwrap_or("failed").to_string();
                    return json!({"ok": false, "code": code, "error": friendly_error(&code, &ev["message"])});
                }
                Some("exit") => return failed(ev["message"].as_str().filter(|m| !m.is_empty()).unwrap_or("helper exited")),
                _ => {}
            }
        }
    }
    let _ = HELPER.send(&format!("cancel {sid}")).await;
    failed("Windows speech took too long to start.")
}

/// Long-poll: events after `cursor` for `sid`; `active` is false once the session ended.
pub async fn poll_session(sid: &str, cursor: i64, wait_ms: i64) -> Value {
    let wait = Duration::from_millis(u64::try_from(wait_ms.clamp(0, 2000)).unwrap_or(0));
    let (pairs, next) = HELPER.wait_events(sid, u64::try_from(cursor).unwrap_or(0), wait).await;
    let mut events: Vec<Value> = pairs.into_iter().map(|(_, ev)| ev).collect();
    for ev in events.iter_mut().filter(|ev| ev["t"] == "error") {
        let code = ev["code"].as_str().unwrap_or_default().to_string();
        ev["message"] = json!(friendly_error(&code, &ev["message"]));
    }
    let ended = events.iter().any(|ev| ev["t"] == "ended" || ev["t"] == "exit");
    json!({"ok": true, "events": events, "cursor": next, "active": !ended})
}

/// Graceful stop: the last phrase still arrives as a final before `ended`.
pub async fn stop_session(sid: &str) -> Value {
    match HELPER.send(&format!("stop {sid}")).await {
        Ok(()) => json!({"ok": true}),
        Err(error) => json!({"ok": false, "error": error}),
    }
}

pub async fn cancel_session(sid: &str) -> Value {
    match HELPER.send(&format!("cancel {sid}")).await {
        Ok(()) => json!({"ok": true}),
        Err(error) => json!({"ok": false, "error": error}),
    }
}

const SETTINGS_PAGES: [(&str, &str); 4] = [
    ("speech_privacy", "ms-settings:privacy-speech"),
    ("mic_privacy", "ms-settings:privacy-microphone"),
    ("sound_input", "ms-settings:sound"),
    ("voice_download", "ms-settings:speech"),
];

/// A whitelisted Windows Settings page (the person flips the switch there).
pub fn settings_uri(page: &str) -> Option<&'static str> {
    SETTINGS_PAGES.iter().find(|(name, _)| *name == page.trim()).map(|(_, uri)| *uri)
}

pub async fn open_windows_settings(page: &str) -> Value {
    let Some(uri) = settings_uri(page).filter(|_| cfg!(windows)) else { return json!({"ok": false, "error": "unknown settings page"}) };
    // Not waited on: Settings outlives the call.
    match tokio::process::Command::new("explorer.exe").arg(uri).stdin(Stdio::null()).spawn() {
        Ok(_) => json!({"ok": true}),
        Err(error) => json!({"ok": false, "error": error.to_string()}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_codes_get_their_own_words_and_junk_is_dropped() {
        assert!(friendly_error("mic_privacy", &json!("x")).starts_with("Windows blocked the microphone"));
        assert_eq!(friendly_error("failed", &json!("The text associated with this error code could not be found.\r\n  Boom ")), "Boom");
        assert_eq!(friendly_error("failed", &Value::Null), "Windows speech failed.");
    }

    #[test]
    fn only_listed_settings_pages_open() {
        assert_eq!(settings_uri("mic_privacy"), Some("ms-settings:privacy-microphone"));
        assert_eq!(settings_uri("ms-settings:anything"), None);
    }

    #[tokio::test]
    async fn a_poll_with_no_helper_comes_back_empty_and_on_time() {
        let started = std::time::Instant::now();
        let polled = poll_session("nobody", 0, 50).await;
        assert_eq!((polled["ok"].clone(), polled["events"].clone(), polled["active"].clone()), (json!(true), json!([]), json!(true)));
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}
