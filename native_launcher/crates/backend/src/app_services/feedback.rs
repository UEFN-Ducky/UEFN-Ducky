//! Settings → Support feedback to the public uefnducky.org form (`frontend/feedback_submit.py`).
//! Always the official form, never the signed-in account's own site address.
//! Each message leads with the PC and app facts a crash report has (version, Windows build,
//! memory, the start-up stages, the last crash), never chat text, file names or folders: a
//! one-word "lag" is only worth something next to them.

use std::path::Path;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use regex::Regex;
use reqwest::header::{self, HeaderMap, HeaderValue};
use reqwest::Url;
use serde_json::{json, Map, Value};

use crate::api::privacy::scrub;
use crate::api::reports::boot::memory_sample;
use crate::api::reports::{get_errors, get_log};
use crate::api::site::{app_version, send, USER_AGENT};
use crate::api::Api;
use crate::store::account;
use crate::store::pyjson::{pystr, truthy};

type Fields = Map<String, Value>;

pub const FORM_ID: &str = "uefn-ducky-feedback";
const COLLECT_URL: &str = "https://uefnducky.org/api/v1/plugins/custom-forms/collect/submit";
const ORIGIN: &str = "https://uefnducky.org";
const ERROR_LOG_MAX_BYTES: usize = 8000;
const SEND_TIMEOUT: Duration = Duration::from_secs(20);
/// Enough of the start to see where it slowed down or stopped.
const STAGES_SENT: usize = 12;
const CRASH_LINE_MAX: usize = 200;
/// The crash folder's report files (`reports::disk::REPORT_ID`), with the date and time in groups.
static REPORT_FILE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:sent|kept)-(\d{4})(\d{2})(\d{2})-(\d{2})(\d{2})\d{2}(?:-\d+)?\.json$").expect("a fixed pattern"));
/// A start-up stage is a code word; anything else could be a path and is left out.
static STAGE_NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_-]{1,40}$").expect("a fixed pattern"));

/// `support_dump._SECRET_RE`: OpenAI-style, Bearer and `api_key=` values, and Google
/// (`AIza…`), GitHub (`ghp_…`, `github_pat_…`) and Slack (`xox?-…`) keys.
static SECRET: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)(sk-[A-Za-z0-9_-]{8,}|Bearer\s+\S+|api[_-]?key\s*[:=]\s*\S+",
        r"|AIza[0-9A-Za-z_-]{20,}|gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|xox[abprs]-[A-Za-z0-9-]{10,})",
    ))
    .expect("a fixed pattern")
});

/// Python's `str.isspace`, which also counts the four separator controls.
fn py_space(ch: char) -> bool {
    ch.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&ch)
}

/// `support_dump._redact`: keys out, then personal data.
pub fn redact(text: &str) -> String {
    scrub(&SECRET.replace_all(text, "[redacted]"))
}

/// `_clip_error_log`: redacted, at most 8000 UTF-8 bytes, a cut character dropped.
fn clip(raw: &str) -> String {
    let text = redact(raw.trim_matches(py_space));
    if text.len() <= ERROR_LOG_MAX_BYTES {
        return text;
    }
    let end = (0..=ERROR_LOG_MAX_BYTES).rev().find(|i| text.is_char_boundary(*i)).unwrap_or(0);
    text[..end].trim_end_matches(py_space).to_string()
}

/// `usage_stats.platform_label`. ponytail: `api/usage.rs::platform` is private; same table.
fn platform() -> &'static str {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => "windows-x64",
        ("windows", "aarch64") => "windows-arm64",
        ("linux", "x86_64") => "linux-x64",
        ("linux", "aarch64") => "linux-arm64",
        ("macos", "x86_64") => "macos-x64",
        ("macos", "aarch64") => "macos-arm64",
        _ => "other",
    }
}

/// `build_payload`: the form's body. The form drops unknown keys, so the platform leads the error log.
pub fn payload(message: &str, email: &str, error_log: &str, app_log: &str, version: &str, platform: &str) -> Value {
    let error_log = if platform.is_empty() { error_log.to_string() } else { format!("Platform: {platform}\n{error_log}").trim_matches(py_space).to_string() };
    let mut body = json!({"formId": FORM_ID, "message": message.trim_matches(py_space), "source": "desktop", "app_version": version.trim_matches(py_space), "_hp": ""});
    let email = email.trim_matches(py_space);
    if !email.is_empty() {
        body["email"] = email.into();
    }
    for (key, raw) in [("error_log", error_log.as_str()), ("app_log", app_log)] {
        let clipped = clip(raw);
        if !clipped.is_empty() {
            body[key] = clipped.into();
        }
    }
    body
}

/// Words of `text` that hold no path: a file or folder name never leaves with feedback.
fn no_paths(text: &str) -> String {
    text.split_whitespace().filter(|word| !word.contains(['\\', '/'])).collect::<Vec<_>>().join(" ")
}

/// The run's start-up stages, `[[name, seconds], ...]`, the last few as `name 1.2s`.
fn stage_line(record: &Fields) -> String {
    let rows = record.get("stages").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    let named: Vec<String> = rows
        .iter()
        .filter_map(|row| {
            let row = row.as_array()?;
            let name = row.first()?.as_str().filter(|name| STAGE_NAME.is_match(name))?;
            Some(format!("{name} {:.1}s", row.get(1)?.as_f64()?))
        })
        .collect();
    named[named.len().saturating_sub(STAGES_SENT)..].join(", ")
}

/// The PC and app part of a feedback message, from what a crash report reads: `memory` is a
/// [`memory_sample`], `record` this run's `crash/boot.json`. Only these named numbers go:
/// the sample's list of other programs stays on the PC.
pub fn details(version: &str, windows: &str, memory: &Fields, record: &Fields, last_crash: &str) -> String {
    let number = |key: &str| memory.get(key).and_then(Value::as_f64);
    let mut lines = vec![format!("App {}", if version.is_empty() { "?" } else { version })];
    if !windows.is_empty() {
        lines.push(format!("Windows: {windows}"));
    }
    if let (Some(free), Some(total)) = (number("free_gb"), number("total_gb")) {
        lines.push(format!("PC memory: {free} GB free of {total} GB"));
    }
    let own: Vec<String> = [("app_mb", "app"), ("webview_mb", "WebView2"), ("launcher_mb", "window"), ("agents_mb", "agents")]
        .into_iter()
        .filter_map(|(key, label)| number(key).map(|mb| format!("{label} {mb} MB")))
        .collect();
    if !own.is_empty() {
        lines.push(format!("Ducky's memory: {}", own.join(", ")));
    }
    let stages = stage_line(record);
    if !stages.is_empty() {
        lines.push(format!("Start-up stages: {stages}"));
    }
    let crash = no_paths(last_crash);
    lines.push(format!("Last crash: {}", if crash.is_empty() { "none kept".to_string() } else { crash.chars().take(CRASH_LINE_MAX).collect() }));
    redact(&lines.join("\n"))
}

/// The newest crash report kept in `dir`, as `2026-12-20 14:03 · Ducky crashed while starting
/// (last stage: hello)`; `""` when there is none.
#[allow(clippy::disallowed_methods)] // called on a blocking thread
fn last_crash(dir: &Path) -> String {
    let named = |entry: std::fs::DirEntry| {
        let name = entry.file_name().to_string_lossy().into_owned();
        REPORT_FILE.is_match(&name).then(|| (name, entry.path()))
    };
    let mut found: Vec<(String, std::path::PathBuf)> = std::fs::read_dir(dir).into_iter().flatten().flatten().filter_map(named).collect();
    // `sent-` and `kept-` sort by the date after the first dash, not by the word.
    found.sort_by_key(|(name, _)| name.split_once('-').map(|(_, date)| date.to_lowercase()).unwrap_or_default());
    let Some((name, path)) = found.pop() else { return String::new() };
    let body: Value = std::fs::read_to_string(&path).ok().and_then(|text| serde_json::from_str(&text).ok()).unwrap_or(Value::Null);
    let message = body.get("message").and_then(Value::as_str).unwrap_or_default();
    let message = message.strip_prefix("Crash report:").unwrap_or(message).trim();
    let Some(at) = REPORT_FILE.captures(&name) else { return String::new() };
    if message.is_empty() {
        return String::new();
    }
    format!("{}-{}-{} {}:{} · {message}", &at[1], &at[2], &at[3], &at[4], &at[5])
}

#[allow(clippy::disallowed_methods)] // called on a blocking thread
fn read_object(path: &Path) -> Fields {
    match std::fs::read_to_string(path).ok().and_then(|text| serde_json::from_str(&text).ok()) {
        Some(Value::Object(body)) => body,
        _ => Fields::new(),
    }
}

/// `Windows 11 (build 26300)`: the real build, from the registry (`GetVersionEx` hides it).
#[cfg(windows)]
fn windows_label() -> String {
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ};
    let wide = |text: &str| text.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let (key, value) = (wide(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion"), wide("CurrentBuildNumber"));
    let (mut text, mut bytes) = (vec![0u16; 32], 64u32);
    // SAFETY: `key` and `value` end in NUL; `text` holds `bytes` bytes.
    let read = unsafe { RegGetValueW(HKEY_LOCAL_MACHINE, key.as_ptr(), value.as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), text.as_mut_ptr().cast(), &mut bytes) } == 0;
    let build = read.then(|| String::from_utf16_lossy(&text[..(bytes as usize / 2).min(text.len())]).trim_end_matches('\0').parse::<u32>().ok()).flatten();
    match build {
        Some(build) => format!("Windows {} (build {build})", if build >= 22000 { 11 } else { 10 }),
        None => "Windows (build unknown)".to_string(),
    }
}

#[cfg(not(windows))]
fn windows_label() -> String {
    format!("{} {}", std::env::consts::OS, std::env::consts::ARCH)
}

/// [`details`] for this PC now; `""` if it can't be read. Reads files and the process list.
async fn pc_details() -> String {
    tokio::task::spawn_blocking(|| {
        let dir = crate::app_data_dir().join("crash");
        details(app_version(), &windows_label(), &memory_sample(None), &read_object(&dir.join("boot.json")), &last_crash(&dir))
    })
    .await
    .unwrap_or_default()
}

/// Under the parity tests the form is the fake site (the signed-in address, plain http on
/// this PC), as `reports::collect_url` does; nothing reaches the real site.
async fn collect_url(api: &Api) -> Option<Url> {
    if std::env::var_os("DUCKY_TESTS_ISOLATED_APPDATA").is_none() {
        return Url::parse(COLLECT_URL).ok();
    }
    let login = account::login(api.repos.store().await.ok()?).await.ok()?;
    let base = login["base_url"].as_str().unwrap_or_default().to_string();
    let path = COLLECT_URL.strip_prefix(ORIGIN)?;
    base.starts_with("http://127.0.0.1:").then(|| Url::parse(&format!("{}{path}", base.trim_end_matches('/'))).ok()).flatten()
}

/// `_user_error` for an answer of `status` (0: none came, or it was not JSON).
fn user_error(status: u16, detail: Option<&Map<String, Value>>) -> String {
    match status {
        403 => "Could not reach the feedback form (blocked).".into(),
        429 => "Too many submissions — try again in a minute.".into(),
        400..=499 => {
            let said = detail.map(|d| [d.get("error"), d.get("message")].into_iter().flatten().find(|v| truthy(v)).map(pystr).unwrap_or_default()).unwrap_or_default();
            let said = said.trim_matches(py_space);
            if said.is_empty() { "The form rejected that message.".into() } else { said.chars().take(200).collect() }
        }
        _ => "Could not send feedback — check your connection.".into(),
    }
}

async fn post(api: &Api, body: &Value) -> Result<(), String> {
    let Some(url) = collect_url(api).await else { return Err(user_error(0, None)) };
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert(header::ORIGIN, HeaderValue::from_static(ORIGIN));
    if let Ok(agent) = HeaderValue::from_str(&USER_AGENT) {
        headers.insert(header::USER_AGENT, agent);
    }
    let answer = send(reqwest::Method::POST, url, headers, Some(body.to_string()), SEND_TIMEOUT).await.map_err(|_| user_error(0, None))?;
    if answer.status >= 400 {
        return Err(user_error(answer.status, answer.parsed.as_ref()));
    }
    // `http_json`: an empty body is fine, any other must be JSON.
    let raw = answer.raw.trim();
    if raw.is_empty() || serde_json::from_str::<Value>(raw).is_ok() { Ok(()) } else { Err(user_error(0, None)) }
}

fn joined(lines: Result<Value, String>) -> String {
    lines.ok().and_then(|v| v.as_array().cloned()).unwrap_or_default().iter().map(pystr).collect::<Vec<_>>().join("\n")
}

/// Panel `submit_feedback(payload)`: `{message, email, include_errors, include_log}`.
pub async fn submit_feedback(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let none = Map::new();
    let data = args.get("payload").and_then(Value::as_object).unwrap_or(&none);
    let said = |key: &str| data.get(key).filter(|v| truthy(v)).map(pystr).unwrap_or_default();
    let message = said("message");
    let message = message.trim_matches(py_space);
    if message.is_empty() {
        return Ok(json!({"ok": false, "error": "Write a short message first."}));
    }
    let error_log = if data.get("include_errors").is_some_and(truthy) { joined(get_errors(Arc::clone(&api), Map::new()).await) } else { String::new() };
    // The details lead, so the form's size limit cuts the error lines instead.
    let error_log = match pc_details().await {
        facts if facts.is_empty() => error_log,
        facts if error_log.is_empty() => facts,
        facts => format!("{facts}\n\n{error_log}"),
    };
    let app_log = if data.get("include_log").is_some_and(truthy) { joined(get_log(Arc::clone(&api), Map::new()).await) } else { String::new() };
    let body = payload(message, &said("email"), &error_log, &app_log, app_version(), platform());
    Ok(match post(&api, &body).await {
        Ok(()) => json!({"ok": true}),
        Err(error) => json!({"ok": false, "error": error}),
    })
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)] // a temp folder of the test's own
mod tests {
    use super::*;

    fn sample() -> Fields {
        let memory = json!({
            "at": 1.0, "free_gb": 3.2, "total_gb": 15.9, "app_mb": 412.5, "webview_mb": 900.0,
            "threads": 80, "handles": 900, "agents_mb": 120, "agents_n": 2,
            "top_other": [["Discord", 500], ["SecretGame", 300]],
        });
        memory.as_object().cloned().unwrap_or_default()
    }

    fn record(stages: Value) -> Fields {
        json!({"version": "1.2.553", "state": "ok", "stages": stages}).as_object().cloned().unwrap_or_default()
    }

    /// A temp folder no other test uses, emptied first.
    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("ducky-feedback-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a temp folder");
        dir
    }

    #[test]
    fn feedback_details_carry_the_version_windows_memory_stages_and_last_crash() {
        let stages = json!([["launch", 0.0], ["hello", 1.24], ["page_started", 3.5]]);
        let text = details("1.2.553", "Windows 11 (build 26300)", &sample(), &record(stages), "2026-12-20 14:03 · Ducky crashed while starting (last stage: hello)");
        assert!(text.contains("App 1.2.553"), "{text}");
        assert!(text.contains("Windows: Windows 11 (build 26300)"), "{text}");
        assert!(text.contains("PC memory: 3.2 GB free of 15.9 GB"), "{text}");
        assert!(text.contains("Ducky's memory: app 412.5 MB, WebView2 900 MB, agents 120 MB"), "{text}");
        assert!(text.contains("Start-up stages: launch 0.0s, hello 1.2s, page_started 3.5s"), "{text}");
        assert!(text.contains("Last crash: 2026-12-20 14:03 · Ducky crashed while starting (last stage: hello)"), "{text}");
        // Other programs on the PC are not ours to send.
        assert!(!text.contains("Discord") && !text.contains("SecretGame"), "{text}");
    }

    #[test]
    fn feedback_details_hold_no_user_folder_file_name_or_path() {
        let stages = json!([["launch", 0.0], [r"C:\Users\bob\notes.txt", 1.0], ["hello", 2.0]]);
        let crash = r"2026-12-20 14:03 · Ducky crashed in C:\Users\bob\Documents\Island\main.verse and /home/bob/x.log";
        let text = details("1.2.553", "Windows 11 (build 26300)", &sample(), &record(stages), crash);
        for word in ["bob", "Users", "notes.txt", "main.verse", "x.log", "Documents", "Island"] {
            assert!(!text.contains(word), "{word} in {text}");
        }
        assert!(text.contains("Start-up stages: launch 0.0s, hello 2.0s"), "{text}");
        assert!(text.contains("Last crash: 2026-12-20 14:03 · Ducky crashed in and"), "{text}");
    }

    #[test]
    fn feedback_details_say_when_no_crash_was_kept_and_skip_what_could_not_be_read() {
        let text = details("1.2.553", "", &Fields::new(), &Fields::new(), "");
        assert_eq!(text, "App 1.2.553\nLast crash: none kept");
    }

    #[test]
    fn the_last_crash_is_the_newest_report_whether_sent_or_kept() {
        let dir = scratch("last-crash");
        let write = |name: &str, message: &str| std::fs::write(dir.join(name), json!({"message": message}).to_string()).expect("a report");
        write("sent-20261201-090000.json", "Crash report: Ducky closed by itself while running");
        write("kept-20261220-140312.json", "Crash report: Ducky crashed while starting (last stage: hello)");
        write("kept-20261110-080000.json", "Crash report: older");
        write("boot.json", "not a report");
        assert_eq!(last_crash(&dir), "2026-12-20 14:03 · Ducky crashed while starting (last stage: hello)");
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(last_crash(&dir), "");
    }

    #[test]
    fn the_details_lead_the_error_log_the_form_receives() {
        let facts = details("1.2.553", "Windows 11 (build 26300)", &sample(), &Fields::new(), "");
        let body = payload("lag", "", &facts, "", "1.2.553", "windows-x64");
        let log = body["error_log"].as_str().unwrap_or_default();
        assert!(log.starts_with("Platform: windows-x64\nApp 1.2.553\nWindows: Windows 11 (build 26300)\nPC memory:"), "{log}");
        assert_eq!(body["message"], "lag");
    }
}
