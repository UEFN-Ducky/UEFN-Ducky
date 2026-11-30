//! `uefn/editor.py`'s `take_high_res_screenshot`: the listener grabs the viewport buffer and
//! may write the PNG a frame later, so the host waits for the file, saves it in the calling
//! chat's attachments (never Temp or the project) and answers the JSON plus the picture.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use base64::Engine;
use serde_json::{json, Map, Value};

use crate::store::pyjson::pystr;
use crate::tools::core::{answer, arg_bool, tool_json};
use crate::tools::Run;
use crate::tools_uefn::spec::{params, send, Arg, Simple, Ty, R, V};

pub fn tools() -> HashMap<&'static str, Run> {
    HashMap::from([("take_high_res_screenshot", (|a, w| Box::pin(take_high_res_screenshot(a, w))) as Run)])
}

/// `_SCREENSHOT_FILE_WAIT_SEC`: how long the PNG may take to land after the call.
const FILE_WAIT: Duration = Duration::from_secs(8);

static SCREENSHOT: Simple = Simple {
    name: "take_high_res_screenshot",
    command: "take_high_res_screenshot",
    timeout: Some(45.0),
    args: &[
        Arg { name: "width", ty: Ty::Int, nullable: false, default: Some("1280") },
        Arg { name: "height", ty: Ty::Int, nullable: false, default: Some("720") },
        Arg { name: "filename", ty: Ty::Str, nullable: false, default: Some("\"\"") },
        Arg { name: "pretty", ty: Ty::Bool, nullable: false, default: Some("false") },
    ],
    params: &[
        ("width", V::Arg("width"), R::Always),
        ("height", V::Arg("height"), R::Always),
        ("filename", V::Arg("filename"), R::Always),
    ],
};

fn field(result: &Map<String, Value>, key: &str) -> String {
    pystr(result.get(key).filter(|v| !v.is_null()).unwrap_or(&json!(""))).trim().to_string()
}

fn has_file(path: &str) -> bool {
    !path.is_empty() && Path::new(path).metadata().is_ok_and(|m| m.is_file() && m.len() > 0)
}

/// `wait_for_screenshot_file`: base64 in hand, or the PNG on disk within [`FILE_WAIT`].
/// Call from `spawn_blocking`.
#[allow(clippy::disallowed_methods)] // inside spawn_blocking
fn wait_for_file(mut result: Map<String, Value>) -> Map<String, Value> {
    if !field(&result, "png_base64").is_empty() {
        return result;
    }
    let path = field(&result, "path");
    if path.is_empty() {
        result.insert("error".into(), json!("Screenshot failed: the listener returned no path, so no PNG was written. Reload the listener and retry; if it persists, viewport capture is unavailable in this UEFN build."));
        return result;
    }
    if has_file(&path) {
        result.remove("await_path");
        return result;
    }
    let deadline = Instant::now() + FILE_WAIT;
    while Instant::now() < deadline {
        if has_file(&path) {
            result.remove("await_path");
            result.remove("hint");
            return result;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    result.insert("error".into(), json!(format!("Screenshot file not ready after {}s: {path}. Retry once; if UEFN was frozen, reload the listener (viewport capture path).", FILE_WAIT.as_secs())));
    result
}

/// `_drop_temp_capture`: only a listener leftover under `%TEMP%/ducky_captures` goes.
#[allow(clippy::disallowed_methods)] // inside spawn_blocking
fn drop_temp_capture(path: &str) {
    let captures = std::env::temp_dir().join("ducky_captures");
    let (Ok(src), Ok(root)) = (Path::new(path).canonicalize(), captures.canonicalize()) else { return };
    if src.starts_with(&root) {
        let _ = std::fs::remove_file(src);
    }
}

/// `_png_bytes`: the base64 the listener sent, else the file it wrote (then dropped from Temp).
#[allow(clippy::disallowed_methods)] // inside spawn_blocking
fn png_bytes(result: &Map<String, Value>) -> Vec<u8> {
    let (path, b64) = (field(result, "path"), field(result, "png_base64"));
    let raw = if !b64.is_empty() {
        base64::engine::general_purpose::STANDARD.decode(b64).unwrap_or_default()
    } else if Path::new(&path).is_file() {
        std::fs::read(&path).unwrap_or_default()
    } else {
        Vec::new()
    };
    if !path.is_empty() {
        drop_temp_capture(&path);
    }
    raw
}

/// `_enrich_screenshot`: the PNG saved in the chat, base64 kept out of the answer.
async fn enrich(result: Map<String, Value>, conv_id: &str) -> Map<String, Value> {
    let kept = result.clone();
    let raw = tokio::task::spawn_blocking(move || png_bytes(&kept)).await.unwrap_or_default();
    let mut out = result;
    out.remove("png_base64");
    if raw.is_empty() {
        return out;
    }
    let saved = match crate::bridge::island_host::app().filter(|_| !conv_id.is_empty()) {
        Some(api) => crate::sandbox::capture::save_png(api, conv_id, "uefn_viewport", raw).await,
        None => json!({"ok": false}),
    };
    let saved_path = pystr(saved.get("path").unwrap_or(&json!(""))).to_string();
    if saved["ok"] != true || !PathBuf::from(&saved_path).is_file() {
        let error = saved.get("error").filter(|e| crate::store::pyjson::truthy(e)).cloned().unwrap_or_else(|| json!("Screenshot was not saved: no active chat."));
        out.insert("error".into(), json!(pystr(&error)));
        out.remove("path");
        return out;
    }
    for (key, from) in [("path", "path"), ("capture_path", "capture_path"), ("media_url", "media_url"), ("capture_filename", "filename"), ("conv_id", "conv_id")] {
        out.insert(key.into(), saved.get(from).cloned().unwrap_or(json!("")));
    }
    out.insert("bytes".into(), saved["bytes"].clone());
    out.insert("hint".into(), json!("Capture is in this chat's AppData attachments folder. Image is also returned as MCP image content when available."));
    out.remove("await_path");
    out.remove("error");
    out
}

async fn take_high_res_screenshot(args: Value, identity: Value) -> Value {
    let row = &SCREENSHOT;
    let pretty = arg_bool(&args, "pretty");
    let shot = async {
        let sent = params(row, &args)?;
        send(&identity, row.command, &sent, row.timeout).await
    };
    let result = match shot.await {
        Ok(Value::Object(result)) => result,
        Ok(other) => return answer(row.name, Ok(tool_json(&other, pretty))),
        Err(error) => return answer(row.name, Err(error)),
    };
    let failed = |r: &Map<String, Value>| r.get("error").is_some_and(crate::store::pyjson::truthy);
    if failed(&result) && field(&result, "path").is_empty() && field(&result, "png_base64").is_empty() {
        return answer(row.name, Ok(tool_json(&Value::Object(result), pretty)));
    }
    let result = tokio::task::spawn_blocking(move || wait_for_file(result)).await.unwrap_or_default();
    let has_bytes = !field(&result, "png_base64").is_empty() || Path::new(&field(&result, "path")).is_file();
    if failed(&result) && !has_bytes {
        return answer(row.name, Ok(tool_json(&Value::Object(result), pretty)));
    }
    let out = enrich(result, identity["conv_id"].as_str().unwrap_or_default()).await;
    let path = field(&out, "path");
    let mut answered = answer(row.name, Ok(tool_json(&Value::Object(out), pretty)));
    if Path::new(&path).is_file() {
        let picture = tokio::task::spawn_blocking(move || crate::sandbox::capture::model_picture(Path::new(&path))).await.ok().flatten();
        if let (Some(picture), Some(content)) = (picture, answered["content"].as_array_mut()) {
            content.push(picture);
        }
    }
    answered
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_path_is_a_failed_capture() {
        let out = wait_for_file(Map::from_iter([("ok".to_string(), json!(true))]));
        assert!(out["error"].as_str().unwrap().starts_with("Screenshot failed: the listener returned no path"));
    }

    #[test]
    fn base64_needs_no_file() {
        let given = Map::from_iter([("png_base64".to_string(), json!("iVBO")), ("await_path".to_string(), json!(true))]);
        assert_eq!(wait_for_file(given.clone()), given);
    }
}
