//! What a model sees of a message's attachments: images and video frames as provider blocks
//! (`multimodal_content.py`), attached text files whole or saved to read in parts
//! (`attached_files.py`), and a capture tool's PNG sent along to the next step
//! (`capture_vision.py`).
//!
//! An attachment is its JSON, with `MessageAttachment`'s fields as keys (`kind`, `name`,
//! `mime`, `data_base64`, `text`, `file_path`, `size_bytes`, `frames` as [path, seconds],
//! `inline_ok`, `omitted`, `transcript`). The functions that read frames or captures touch
//! the disk: call them inside `spawn_blocking`.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use base64::Engine;
use regex::Regex;
use serde_json::{json, Value};

use crate::files::ignore::IgnorePolicy;
use crate::store::pyjson::{float, pystr, truthy};

fn s(v: &Value) -> String {
    if truthy(v) { pystr(v) } else { String::new() }
}

fn b64(raw: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(raw)
}

// ---- images and videos ---------------------------------------------------------------

/// Images with pixels and videos with a file: what a provider can see.
pub fn media_attachments(attachments: &[Value]) -> Vec<&Value> {
    attachments
        .iter()
        .filter(|a| (a["kind"] == "image" && truthy(&a["data_base64"])) || (a["kind"] == "video" && truthy(&a["file_path"])))
        .collect()
}

fn mmss(t: f64) -> String {
    let secs = t.trunc() as i64;
    format!("{:02}:{:02}", secs.div_euclid(60), secs.rem_euclid(60))
}

/// (label, jpeg bytes) for each frame the agent may read.
#[allow(clippy::disallowed_methods)] // callers run this in spawn_blocking
fn video_frames(att: &Value, policy: &IgnorePolicy) -> Vec<(String, Vec<u8>)> {
    let frames = att["frames"].as_array().cloned().unwrap_or_default();
    let n = frames.len();
    let name = s(&att["name"]);
    frames
        .iter()
        .enumerate()
        .filter_map(|(k, frame)| {
            let path = PathBuf::from(pystr(&frame[0]));
            policy.require(&path).ok()?;
            let raw = std::fs::read(&path).ok()?;
            Some((format!("Video \"{name}\" — frame {}/{n} at {}", k + 1, mmss(float(&frame[1]).unwrap_or(0.0))), raw))
        })
        .collect()
}

fn video_note(att: &Value) -> String {
    let (name, path) = (s(&att["name"]), s(&att["file_path"]));
    format!(
        "[Video \"{name}\" attached: {path} (not sent to you). Only if the request needs what is in it: web_video(url=\"{path}\", overview=8) for contact sheets, 8 frames per picture, or frames=[seconds].]"
    )
}

fn transcript_text(att: &Value) -> String {
    format!("Transcript of video \"{}\":\n{}", s(&att["name"]), s(&att["transcript"]))
}

fn omitted_note(att: &Value) -> String {
    format!("[Video \"{}\" sent earlier — not re-attached to keep the request small]", s(&att["name"]))
}

/// The blocks of one message in a provider's shape: `text(t)` and `image(mime, base64)`.
fn blocks(text: &str, attachments: &[Value], policy: &IgnorePolicy, text_block: impl Fn(String) -> Value, image: impl Fn(&str, &str) -> Value) -> Vec<Value> {
    let mut out = Vec::new();
    if !text.is_empty() {
        out.push(text_block(text.to_string()));
    }
    for att in media_attachments(attachments) {
        if att["kind"] == "image" {
            let mime = s(&att["mime"]);
            out.push(image(if mime.is_empty() { "image/png" } else { &mime }, &s(&att["data_base64"])));
            continue;
        }
        if truthy(&att["omitted"]) {
            out.push(text_block(omitted_note(att)));
            continue;
        }
        let frames = video_frames(att, policy);
        if truthy(&att["transcript"]) {
            out.push(text_block(transcript_text(att)));
        }
        if frames.is_empty() {
            out.push(text_block(video_note(att)));
        }
        for (label, raw) in frames {
            out.push(text_block(label));
            out.push(image("image/jpeg", &b64(&raw)));
        }
    }
    out
}

/// `build_anthropic_user_content`: the text alone when nothing can be seen, else blocks.
pub fn anthropic_user_content(text: &str, attachments: &[Value], policy: &IgnorePolicy) -> Value {
    if media_attachments(attachments).is_empty() {
        return json!(text);
    }
    let out = blocks(text, attachments, policy, |t| json!({"type": "text", "text": t}), |mime, data| {
        json!({"type": "image", "source": {"type": "base64", "media_type": mime, "data": data}})
    });
    if out.is_empty() { json!(text) } else { Value::from(out) }
}

/// `build_openai_user_content`.
pub fn openai_user_content(text: &str, attachments: &[Value], policy: &IgnorePolicy) -> Value {
    if media_attachments(attachments).is_empty() {
        return json!(text);
    }
    let out = blocks(text, attachments, policy, |t| json!({"type": "text", "text": t}), |mime, data| {
        json!({"type": "image_url", "image_url": {"url": format!("data:{mime};base64,{data}")}})
    });
    if out.is_empty() { json!(text) } else { Value::from(out) }
}

/// `build_gemini_user_parts`, as Gemini's REST parts (`text` / `inline_data`).
pub fn gemini_user_parts(text: &str, attachments: &[Value], policy: &IgnorePolicy) -> Vec<Value> {
    blocks(text, attachments, policy, |t| json!({"text": t}), |mime, data| json!({"inline_data": {"mime_type": mime, "data": data}}))
}

// ---- attached text files -------------------------------------------------------------

/// Base64 runs (data: URIs, bundled images and fonts) carry nothing a model can read.
static EMBEDDED_DATA: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?:data:[\w.+/-]+;base64,)?[A-Za-z0-9+/]{400,}={0,2}").unwrap());
static MARKDOWN_OR_TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?im)^\s{0,3}(#{1,3})\s+(.+)$|<h([1-3])[^>]*>").unwrap());
static TAGS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<[^>]+>").unwrap());
/// `</h1>`..`</h3>` in any case (the backreference `</h\3>` Rust's regex has not).
static CLOSE_TAGS: LazyLock<[Regex; 3]> = LazyLock::new(|| [1, 2, 3].map(|n| Regex::new(&format!("(?i)</h{n}>")).unwrap()));
const WRAP_AT: usize = 1000;
pub const INLINE_SHARE_OF_CONTEXT: f64 = 0.10;
pub const INLINE_MAX_TOKENS: i64 = 8_000;
const HEAD_LINES: usize = 120;
const HEAD_CHARS: usize = 8000;

fn size(n: usize) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    if n as f64 >= MB {
        format!("{:.1} MB", n as f64 / MB)
    } else if n >= 1024 {
        format!("{} KB", (n as f64 / 1024.0).round_ties_even() as i64)
    } else {
        format!("{n} bytes")
    }
}

/// `f"{n:,}"`.
fn commas(n: i64) -> String {
    let digits = n.unsigned_abs().to_string();
    let mut out = String::new();
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    if n < 0 { format!("-{out}") } else { out }
}

fn slash(path: &str) -> String {
    path.replace('\\', "/")
}

/// The text with base64 blocks replaced by a short note, and the characters left out.
pub fn strip_embedded_data(text: &str) -> (String, usize) {
    let mut left_out = 0;
    let out = EMBEDDED_DATA.replace_all(text, |m: &regex::Captures| {
        let n = m[0].chars().count();
        left_out += n;
        format!("[embedded data, {}, left out]", size(n))
    });
    (out.into_owned(), left_out)
}

fn wrap(body: &str) -> String {
    let mut lines = Vec::new();
    for line in body.split('\n') {
        let chars: Vec<char> = line.chars().collect();
        if chars.is_empty() {
            lines.push(String::new());
        }
        let mut rest = &chars[..];
        while !rest.is_empty() {
            let (head, tail) = rest.split_at(rest.len().min(WRAP_AT));
            lines.push(head.iter().collect());
            rest = tail;
        }
    }
    lines.join("\n")
}

/// What the readable copy holds: no embedded data, long lines wrapped.
pub fn readable_text(text: &str) -> String {
    wrap(&strip_embedded_data(text).0)
}

pub fn readable_copy_needed(text: &str) -> bool {
    EMBEDDED_DATA.is_match(text) || text.split('\n').any(|l| l.chars().count() > WRAP_AT)
}

pub fn readable_copy_path(full: &Path) -> PathBuf {
    let mut name = full.file_name().unwrap_or_default().to_os_string();
    name.push(".readable.txt");
    full.with_file_name(name)
}

/// Tokens of file text one message may paste whole; 0 = the window is unknown.
pub fn inline_token_budget(context_tokens: i64) -> i64 {
    ((context_tokens.max(0) as f64 * INLINE_SHARE_OF_CONTEXT) as i64).min(INLINE_MAX_TOKENS)
}

/// Markdown `#`–`###` lines and `<h1>`–`<h3>` tags, indented by level.
fn headings(text: &str, limit: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut at = 0;
    while at <= text.len() {
        let Some(m) = MARKDOWN_OR_TAG.captures_at(text, at) else { break };
        let whole = m.get(0).unwrap();
        let (level, title, end) = if let Some(hashes) = m.get(1) {
            (hashes.len(), m[2].trim().to_string(), whole.end())
        } else {
            // `<h(n)…>(.*?)</h(n)>` on one line, the close tag the same level (any case).
            let level: usize = m[3].parse().unwrap_or(1);
            let line_end = text[whole.end()..].find('\n').map_or(text.len(), |i| whole.end() + i);
            match CLOSE_TAGS[level - 1].find(&text[whole.end()..line_end]) {
                Some(close) => {
                    let inner = &text[whole.end()..whole.end() + close.start()];
                    (level, TAGS.replace_all(inner, "").trim().to_string(), whole.end() + close.end())
                }
                None => {
                    at = whole.start() + text[whole.start()..].chars().next().map_or(1, char::len_utf8);
                    continue;
                }
            }
        };
        if !title.is_empty() {
            out.push(format!("{}- {}", "  ".repeat(level - 1), title.chars().take(120).collect::<String>()));
        }
        if out.len() >= limit {
            break;
        }
        at = end;
    }
    out
}

/// `file_block`: (text for the message, "whole" or "parts"). `budget` is what may be pasted
/// whole (0: unknown window, paste whole); with no saved copy it is pasted whole too.
pub fn file_block(name: &str, text: &str, count_tokens: &dyn Fn(&str) -> i64, budget: i64, saved_path: &str, readable_path: &str) -> (String, &'static str) {
    let (body, left_out) = strip_embedded_data(text);
    let tokens = count_tokens(&body);
    let full = slash(saved_path);
    let readable_slashed = slash(readable_path);
    let where_ = if readable_slashed.is_empty() { full.clone() } else { readable_slashed };
    if where_.is_empty() || budget <= 0 || tokens <= budget {
        let note = if left_out > 0 && !full.is_empty() { format!("\n({} of embedded data left out. Full file: {full})", size(left_out)) } else { String::new() };
        return (format!("Attached file: {name}{note}\n```\n{body}\n```"), "whole");
    }
    let readable = if readable_path.is_empty() { body } else { readable_text(text) };
    let lines = readable.matches('\n').count() + 1;
    let mut parts = vec![format!(
        "Attached file: {name} ({}, about {} tokens: too big to paste whole, so it is saved for you to read).",
        size(text.len()),
        commas(tokens)
    )];
    if !full.is_empty() {
        parts.push(format!("Full file: {full}"));
    }
    if !readable_path.is_empty() {
        let extra = if left_out > 0 { format!(", {} of embedded data left out", size(left_out)) } else { String::new() };
        parts.push(format!("Readable copy: {where_} ({} lines{extra})", commas(lines as i64)));
    }
    parts.push(format!("Read it before you answer about it: workspace_read_file with path set to {where_} and start_line / end_line, a few hundred lines at a time."));
    let heads = headings(&readable, 40);
    if !heads.is_empty() {
        parts.push(format!("Headings:\n{}", heads.join("\n")));
    }
    let head: String = readable.split('\n').take(HEAD_LINES).collect::<Vec<_>>().join("\n").chars().take(HEAD_CHARS).collect();
    parts.push(format!("Start of the file:\n```\n{head}\n```"));
    (parts.join("\n"), "parts")
}

// ---- capture tools -------------------------------------------------------------------

const CAPTURE_TOOLS: &[&str] = &[
    "take_high_res_screenshot", "blender_get_viewport_screenshot", "uefn_window_capture", "uefn_popups",
    "fortnite_client_capture", "fortnite_client_move", "ducky_publish_private_version",
];
const MAX_VISION_BYTES: usize = 8 * 1024 * 1024;

pub fn is_capture_tool(name: &str) -> bool {
    CAPTURE_TOOLS.contains(&name.trim())
}

/// A capture result as its object; text may lead with other lines before the JSON one.
fn result_object(data: &Value) -> Option<serde_json::Map<String, Value>> {
    if let Some(obj) = data.as_object() {
        return Some(obj.clone());
    }
    let mut text = data.as_str()?.trim();
    if !text.starts_with('{') && !text.starts_with('[') {
        if let Some(line) = text.lines().map(str::trim).find(|l| l.starts_with('{')) {
            text = line;
        }
    }
    // ponytail: the envelope reader takes a TOON result's top-level fields only, so a TOON
    // `popups`/`files` list is not read; capture tools answer in JSON.
    super::evidence::parse_envelope(text).or_else(|| serde_json::from_str::<Value>(text).ok()?.as_object().cloned())
}

/// `vision_attachments_from_capture_result`: the PNGs a capture tool wrote (its `path`, and
/// each `popups` / `files` item's), as image attachments for the next step.
#[allow(clippy::disallowed_methods)] // callers run this in spawn_blocking
pub fn capture_attachments(tool: &str, data: &Value) -> Vec<Value> {
    if !is_capture_tool(tool) {
        return Vec::new();
    }
    let Some(obj) = result_object(data).filter(|o| !o.is_empty()) else { return Vec::new() };
    let mut paths = vec![s(obj.get("path").unwrap_or(&Value::Null)).trim().to_string()];
    for key in ["popups", "files"] {
        for item in obj.get(key).and_then(Value::as_array).into_iter().flatten().filter(|p| p.is_object()) {
            paths.push(s(&item["path"]).trim().to_string());
        }
    }
    paths
        .iter()
        .filter(|p| !p.is_empty())
        .filter_map(|p| {
            let src = Path::new(p);
            let raw = std::fs::read(src).ok().filter(|_| src.is_file())?;
            if raw.is_empty() || raw.len() > MAX_VISION_BYTES {
                return None;
            }
            let name = src.file_name().map(|n| n.to_string_lossy().into_owned()).filter(|n| !n.is_empty()).unwrap_or_else(|| "capture.png".into());
            Some(json!({"kind": "image", "name": name, "mime": "image/png", "data_base64": b64(&raw)}))
        })
        .collect()
}

/// The parity probe: `content` = {text, attachments} in the three shapes, `files` =
/// [name, text, budget, saved, readable] with tokens = chars / 4, `captures` = [tool, data],
/// and the text helpers.
pub fn probe(body: &Value) -> Value {
    let policy = IgnorePolicy::default();
    let list = |k: &str| body[k].as_array().cloned().unwrap_or_default();
    let count = |t: &str| (t.chars().count() / 4) as i64;
    let content: Vec<Value> = list("content")
        .iter()
        .map(|c| {
            let (text, atts) = (c["text"].as_str().unwrap_or(""), c["attachments"].as_array().cloned().unwrap_or_default());
            json!({"anthropic": anthropic_user_content(text, &atts, &policy), "openai": openai_user_content(text, &atts, &policy), "gemini": gemini_user_parts(text, &atts, &policy)})
        })
        .collect();
    let files: Vec<Value> = list("files")
        .iter()
        .map(|f| {
            let a = |i: usize| f[i].as_str().unwrap_or("").to_string();
            let (text, how) = file_block(&a(0), &a(1), &count, f[2].as_i64().unwrap_or(0), &a(3), &a(4));
            json!([text, how])
        })
        .collect();
    let texts = list("texts");
    let t = |v: &Value| v.as_str().unwrap_or("").to_string();
    json!({
        "content": content,
        "files": files,
        "captures": list("captures").iter().map(|c| Value::from(capture_attachments(c[0].as_str().unwrap_or(""), &c[1]))).collect::<Vec<_>>(),
        "stripped": texts.iter().map(|x| { let (a, b) = strip_embedded_data(&t(x)); json!([a, b]) }).collect::<Vec<_>>(),
        "readable": texts.iter().map(|x| readable_text(&t(x))).collect::<Vec<_>>(),
        "needed": texts.iter().map(|x| readable_copy_needed(&t(x))).collect::<Vec<_>>(),
        "budgets": list("windows").iter().map(|w| inline_token_budget(w.as_i64().unwrap_or(0))).collect::<Vec<_>>(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_shapes_and_notes() {
        let policy = IgnorePolicy::default();
        assert_eq!(anthropic_user_content("hi", &[json!({"kind": "file", "name": "a"})], &policy), json!("hi"));
        let atts = [json!({"kind": "image", "data_base64": "AAA"}), json!({"kind": "video", "name": "v", "file_path": "/v.mp4", "omitted": true})];
        assert_eq!(openai_user_content("", &atts, &policy), json!([
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAA"}},
            {"type": "text", "text": "[Video \"v\" sent earlier — not re-attached to keep the request small]"},
        ]));
        let video = [json!({"kind": "video", "name": "v", "file_path": "/nope.mp4", "frames": [["/nope.jpg", 61.9]], "transcript": "t"})];
        let parts = gemini_user_parts("q", &video, &policy);
        assert_eq!(parts[1], json!({"text": "Transcript of video \"v\":\nt"}));
        assert!(parts[2]["text"].as_str().unwrap().starts_with("[Video \"v\" attached: /nope.mp4"));
        assert_eq!(mmss(61.9), "01:01");
    }

    #[test]
    fn files_whole_or_in_parts() {
        let count = |t: &str| t.len() as i64;
        let blob = "A".repeat(500);
        let (text, how) = file_block("a.txt", &format!("x {blob}"), &count, 100, "", "");
        assert_eq!(how, "whole");
        assert!(text.contains("[embedded data, 500 bytes, left out]"));
        let big = format!("# Title\n<h2 class=x>Sub <b>part</b></h2>\n{}", "line\n".repeat(300));
        let (text, how) = file_block("b.md", &big, &count, 10, "C:\\s\\b.md", "C:\\s\\b.md.readable.txt");
        assert_eq!(how, "parts");
        assert!(text.contains("Full file: C:/s/b.md\nReadable copy: C:/s/b.md.readable.txt (303 lines)"));
        assert!(text.contains("Headings:\n- Title\n  - Sub part"));
        assert_eq!(inline_token_budget(1_000_000), 8000);
        assert_eq!(commas(1234567), "1,234,567");
        assert_eq!(readable_copy_path(Path::new("/a/b.md")), PathBuf::from("/a/b.md.readable.txt"));
        assert!(!is_capture_tool("x") && is_capture_tool(" uefn_popups "));
    }
}
