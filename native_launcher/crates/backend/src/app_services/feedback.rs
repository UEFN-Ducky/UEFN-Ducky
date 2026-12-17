//! Settings → Support feedback to the public uefnducky.org form (`frontend/feedback_submit.py`).
//! Always the official form, never the signed-in account's own site address.

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use regex::Regex;
use reqwest::header::{self, HeaderMap, HeaderValue};
use reqwest::Url;
use serde_json::{json, Map, Value};

use crate::api::privacy::scrub;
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
    let app_log = if data.get("include_log").is_some_and(truthy) { joined(get_log(Arc::clone(&api), Map::new()).await) } else { String::new() };
    let body = payload(message, &said("email"), &error_log, &app_log, app_version(), platform());
    Ok(match post(&api, &body).await {
        Ok(()) => json!({"ok": true}),
        Err(error) => json!({"ok": false, "error": error}),
    })
}
