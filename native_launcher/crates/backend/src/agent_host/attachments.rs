//! `backend/agent/attachments.py`: a user message's raw attachments checked and parsed, file
//! text merged into the message, and how much file text the model's window takes.
//!
//! An attachment is its JSON, as in `agent::turn::media`. Pasting a file whole or by path is
//! `media::file_block`; this module only decides the budget and joins the blocks.
//! ponytail: images saved in a chat (`stored_conv_id`) and videos (`staged_id` / `abs_path`)
//! are resolved by the chat store and video staging, which own those folders; here they parse
//! to nothing. Add them when a Rust send path takes raw attachments.

use base64::Engine;
use serde_json::{json, Map, Value};

use crate::agent::turn::media::{file_block, inline_token_budget, media_attachments};
use crate::agent::turn::pricing::{Gateways, Models};
use crate::agent::turn::{capabilities, video};
use crate::files::ignore::IgnorePolicy;
use crate::store::pyjson::{int, pystr, truthy};

pub const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;
/// Share of the window the files in one message may fill; the rest stays for Ducky's
/// instructions, the chat so far and the reply.
pub const FILE_SHARE_OF_CONTEXT: f64 = 0.75;

fn s(v: &Value) -> String {
    if truthy(v) { pystr(v) } else { String::new() }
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

/// `_strip_data_url_prefix`: `data:<mime>;base64,` off the front.
pub fn strip_data_url_prefix(data: &str) -> &str {
    let data = data.trim();
    if let Some(rest) = data.strip_prefix("data:") {
        if let Some(at) = rest.find(";base64,") {
            if at > 0 && !rest[..at].contains(';') {
                return &rest[at + ";base64,".len()..];
            }
        }
    }
    data
}

/// `parse_attachment_dict`: `Ok(None)` for what is skipped, `Err` for what refuses the send
/// (a protected file in the message being sent, an image over 20 MB).
pub fn parse_one(raw: &Value, current: bool, policy: &IgnorePolicy) -> Result<Option<Value>, String> {
    if !raw.is_object() {
        return Ok(None);
    }
    let kind = s(&raw["kind"]).trim().to_lowercase();
    let name = match s(&raw["name"]).trim() {
        "" => "attachment".to_string(),
        n => n.to_string(),
    };
    let mut mime = s(&raw["mime"]).trim().to_string();
    let protected = ["name", "path", "project_path", "abs_path"].iter().any(|key| {
        let hint = s(&raw[*key]);
        policy.denied_hint(if hint.is_empty() { &name } else { &hint })
    });
    if protected {
        return if current { Err("AI_FILE_IGNORED: this attachment is protected.".into()) } else { Ok(None) };
    }
    match kind.as_str() {
        "image" => {
            let data = strip_data_url_prefix(&s(&raw["data_base64"])).to_string();
            if data.is_empty() {
                return Ok(None);
            }
            let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(&data) else { return Ok(None) };
            if bytes.len() > MAX_IMAGE_BYTES {
                return Err(format!("Image {} exceeds 20MB limit", py_repr(&name)));
            }
            if !mime.starts_with("image/") {
                mime = "image/png".into();
            }
            Ok(Some(json!({"kind": "image", "name": name, "mime": mime, "data_base64": data})))
        }
        // No fixed size: the model's window decides (`fits`).
        "file" => Ok(Some(json!({"kind": "file", "name": name, "mime": mime, "text": s(&raw["text"])}))),
        _ => Ok(None),
    }
}

/// Python's `repr` of a str, as `{name!r}` writes it.
fn py_repr(text: &str) -> String {
    if text.contains('\'') && !text.contains('"') {
        format!("\"{text}\"")
    } else {
        format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'"))
    }
}

/// `parse_attachment_dicts`: `max_images` is the provider's per-message cap, enforced only
/// for the message being sent.
pub fn parse_all(raw: &[Value], current: bool, max_images: usize, policy: &IgnorePolicy) -> Result<Vec<Value>, String> {
    let mut out = Vec::new();
    let mut images = 0;
    for item in raw {
        let Some(att) = parse_one(item, current, policy)? else { continue };
        if att["kind"] == "image" {
            images += 1;
            if current && images > max_images {
                return Err(format!("At most {max_images} images per message"));
            }
        }
        out.push(att);
    }
    Ok(out)
}

/// `merge_file_text_into_content`: the text, then each file pasted whole.
pub fn merge_file_text(text: &str, attachments: &[Value]) -> String {
    let base = text.trim();
    let mut parts: Vec<String> = if base.is_empty() { vec![] } else { vec![base.to_string()] };
    for att in attachments.iter().filter(|a| a["kind"] == "file" && truthy(&a["text"])) {
        parts.push(format!("Attached file: {}\n```\n{}\n```", s(&att["name"]), s(&att["text"])));
    }
    parts.join("\n\n")
}

/// `file_text_budget` from the model's window (`context_tokens`, 0 = never reported) and
/// whether the turn can read a saved file in parts.
pub fn budget(context_tokens: i64, in_parts: bool) -> Value {
    let ctx = context_tokens.max(0);
    json!({
        "context_tokens": ctx,
        "file_max_tokens": if in_parts { 0 } else { (ctx as f64 * FILE_SHARE_OF_CONTEXT) as i64 },
        "file_inline_tokens": if in_parts { inline_token_budget(ctx) } else { 0 },
    })
}

/// `check_file_text_fits`: `Err` names the size when the files would not fit a model that
/// cannot read in parts. `total_tokens` is the files' text counted for that model.
pub fn fits(attachments: &[Value], total_tokens: i64, model: &str, context_tokens: i64, in_parts: bool) -> Result<(), String> {
    let files: Vec<&Value> = attachments.iter().filter(|a| a["kind"] == "file" && truthy(&a["text"])).collect();
    let cap = int(&budget(context_tokens, in_parts)["file_max_tokens"]);
    if files.is_empty() || cap <= 0 || total_tokens <= cap {
        return Ok(());
    }
    let what = if files.len() == 1 { format!("{} is", s(&files[0]["name"])) } else { "These files are".into() };
    Err(format!(
        "{what} about {} tokens. {model} holds {} tokens, so the files in one message can use about {}. Pick a model with a bigger context window, or attach less.",
        commas(total_tokens),
        commas(context_tokens.max(0)),
        commas(cap)
    ))
}

/// What a person's send has to fit: the model its turn runs on, as the gateways listed it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SendLimits {
    pub model: String,
    /// A coding agent (Claude Code, Codex, ...) opens pictures and files itself: its model's
    /// vision is not Ducky's to check, and it always has the tools to read a file in parts.
    pub external: bool,
    /// Settings → Videos "Max images per message", within what the provider takes.
    pub max_images: usize,
    /// The model is in the gateways' list; what it can do is unknown otherwise.
    pub listed: bool,
    pub vision: bool,
    /// The model's window as its API reported it; 0 when it never did.
    pub context_tokens: i64,
    /// The turn can read a saved file in parts, so no file is too big for it.
    pub in_parts: bool,
    /// File text one message pastes whole; a bigger file goes by its saved path (0: whole).
    pub inline_tokens: i64,
}

/// The limits of a send to `model` on `provider` (the chat's recorded one) with `coding_agent`
/// ("ducky" or "" for Ducky's own turn). `settings` are the panel's settings fields.
pub fn send_limits(models: &Models, settings: &Map<String, Value>, provider: &str, model: &str, coding_agent: &str) -> SendLimits {
    let agent = coding_agent.trim().to_lowercase();
    let external = !agent.is_empty() && agent != "ducky";
    let setting = |key: &str| settings.get(key).cloned().unwrap_or(Value::Null);
    let agent_provider = s(&setting("agent_provider")).trim().to_lowercase();
    let mut resolved = models.resolve_provider(model, provider, &Gateways::default());
    if resolved.is_empty() {
        resolved = if provider.trim().is_empty() { agent_provider.clone() } else { provider.trim().to_lowercase() };
    }
    let files = crate::panel_misc::video::file_text_budget(models, &agent_provider, provider, model, &agent);
    let image_max = video::request_image_max(&resolved, models.info(&resolved, model).and_then(|row| row["max_images"].as_i64()));
    let (_, _, max_images) = video::media_limits(&setting("video_max_mb"), &setting("video_frames_per_video"), &setting("max_images_per_message"), image_max);
    SendLimits {
        model: model.trim().to_string(),
        external,
        max_images: max_images.max(0) as usize,
        listed: capabilities::model_in_cache(models, &resolved, model),
        vision: capabilities::supports_vision(models, &resolved, model),
        context_tokens: int(&files["context_tokens"]),
        in_parts: int(&files["file_max_tokens"]) == 0,
        inline_tokens: int(&files["file_inline_tokens"]),
    }
}

/// `prepare_outgoing_user_message`'s refusals, before anything is saved or sent: more
/// pictures than one message may carry, files too big for a model that can't read them in
/// parts, pictures for a listed model that can't see them. A model the gateways' list doesn't
/// know may well see: its pictures go, and an API that can't take them says so itself.
/// `count_tokens` counts a file's text for the model; it runs only when a file could be too big.
pub fn refuse_send(raw: &[Value], limits: &SendLimits, policy: &IgnorePolicy, count_tokens: &dyn Fn(&str) -> i64) -> Result<(), String> {
    let parsed = parse_all(raw, true, limits.max_images, policy)?;
    if !limits.in_parts {
        let total: i64 = parsed.iter().filter(|a| a["kind"] == "file" && truthy(&a["text"])).map(|a| count_tokens(&s(&a["text"]))).sum();
        fits(&parsed, total, &limits.model, limits.context_tokens, limits.in_parts)?;
    }
    if limits.external || !limits.listed || media_attachments(&parsed).is_empty() {
        return Ok(());
    }
    if !limits.vision {
        return Err(format!("Model {} does not support images — pick a vision model or remove images.", py_repr(&limits.model)));
    }
    Ok(())
}

/// `add_file_blocks`: each file whole when it fits `inline_budget`, else by its saved path.
/// `stored` are the saved file rows in the files' order (`path` / `readable_path` under
/// `conv_dir`); each gets `sent` ("whole" / "parts").
pub fn add_file_blocks(content: &str, attachments: &[Value], stored: &mut [Value], conv_dir: &str, inline_budget: i64, count_tokens: &dyn Fn(&str) -> i64) -> String {
    let files: Vec<&Value> = attachments.iter().filter(|a| a["kind"] == "file").collect();
    if !files.iter().any(|a| truthy(&a["text"])) {
        return content.to_string();
    }
    let mut rows: Vec<&mut Value> = stored.iter_mut().filter(|r| r["kind"] == "file").collect();
    let under = |row: &Value, key: &str| {
        let rel = s(&row[key]);
        if conv_dir.is_empty() || rel.is_empty() { String::new() } else { std::path::Path::new(conv_dir).join(rel).to_string_lossy().into_owned() }
    };
    let mut parts: Vec<String> = Vec::new();
    let base = content.trim();
    if !base.is_empty() {
        parts.push(base.to_string());
    }
    for (i, att) in files.iter().enumerate() {
        if !truthy(&att["text"]) {
            continue;
        }
        let row = rows.get_mut(i);
        let (saved, readable) = row.as_ref().map_or_else(Default::default, |r| (under(r, "path"), under(r, "readable_path")));
        let (block, sent) = file_block(&s(&att["name"]), &s(&att["text"]), count_tokens, inline_budget, &saved, &readable);
        if let Some(r) = row {
            if let Some(obj) = r.as_object_mut() {
                obj.insert("sent".into(), json!(sent));
            }
        }
        if !block.is_empty() {
            parts.push(block);
        }
    }
    parts.join("\n\n")
}

/// The parity probe: `{"op": "parse", "raw": [...], "current", "max_images", "rules"}`,
/// `{"op": "merge", "text", "attachments"}`, `{"op": "budget", "context_tokens", "in_parts"}`,
/// `{"op": "fits", "attachments", "total_tokens", "model", "context_tokens", "in_parts"}`.
pub fn probe(body: &Value) -> Value {
    let list = |key: &str| body[key].as_array().cloned().unwrap_or_default();
    let ctx = int(&body["context_tokens"]);
    let in_parts = truthy(&body["in_parts"]);
    let answer = |r: Result<Value, String>| match r {
        Ok(v) => json!({"answer": v}),
        Err(e) => json!({"error": e}),
    };
    match s(&body["op"]).as_str() {
        "parse" => {
            let rules = list("rules").iter().map(pystr).collect();
            let policy = IgnorePolicy::new(rules, vec![], false);
            let max = if body["max_images"].is_null() { 10 } else { int(&body["max_images"]).max(0) as usize };
            answer(parse_all(&list("raw"), truthy(&body["current"]), max, &policy).map(Value::from))
        }
        "merge" => answer(Ok(json!(merge_file_text(&s(&body["text"]), &list("attachments"))))),
        "budget" => answer(Ok(budget(ctx, in_parts))),
        "fits" => answer(fits(&list("attachments"), int(&body["total_tokens"]), &s(&body["model"]), ctx, in_parts).map(|()| Value::Null)),
        other => json!({"error": format!("unknown op {other:?}")}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open() -> IgnorePolicy {
        IgnorePolicy::new(vec![], vec![], false)
    }

    #[test]
    fn images_parse_and_bad_ones_are_skipped() {
        let got = parse_all(&[json!({"kind": "IMAGE", "data_base64": "data:image/jpeg;base64,aGk=", "mime": "text/plain"}), json!({"kind": "image", "data_base64": "!!"}), json!(3)], true, 4, &open()).unwrap();
        assert_eq!(got, vec![json!({"kind": "image", "name": "attachment", "mime": "image/png", "data_base64": "aGk="})]);
        assert!(parse_all(&[json!({"kind": "image", "data_base64": "aGk="}), json!({"kind": "image", "data_base64": "aGk="})], true, 1, &open()).is_err());
    }

    #[test]
    fn files_merge_and_the_cap_names_the_size() {
        let files = vec![json!({"kind": "file", "name": "a.txt", "text": "x"}), json!({"kind": "file", "name": "b", "text": ""})];
        assert_eq!(merge_file_text("  hi ", &files), "hi\n\nAttached file: a.txt\n```\nx\n```");
        assert_eq!(budget(200_000, true), json!({"context_tokens": 200_000, "file_max_tokens": 0, "file_inline_tokens": 8_000}));
        assert!(fits(&files, 200_000, "m", 200_000, true).is_ok());
        let why = fits(&files, 160_000, "m", 200_000, false).unwrap_err();
        assert_eq!(why, "a.txt is about 160,000 tokens. m holds 200,000 tokens, so the files in one message can use about 150,000. Pick a model with a bigger context window, or attach less.");
    }

    fn listed() -> Models {
        Models::from_doc(&json!({"openai": [
            {"id": "blind", "supports_tools": true},
            {"id": "eyes", "supports_vision": true, "supports_tools": true, "context_limit": 200_000},
            {"id": "small", "context_limit": 1_000},
        ]}))
    }

    #[test]
    fn a_send_takes_its_limits_from_the_listed_model_and_the_setting() {
        let settings = json!({"max_images_per_message": 3}).as_object().cloned().unwrap();
        let eyes = send_limits(&listed(), &settings, "openai", "eyes", "ducky");
        assert_eq!((eyes.max_images, eyes.listed, eyes.vision, eyes.in_parts, eyes.inline_tokens), (3, true, true, true, 8_000));
        let small = send_limits(&listed(), &Map::new(), "openai", "small", "");
        assert_eq!((small.max_images, small.context_tokens, small.in_parts, small.external), (500, 1_000, false, false));
        assert!(send_limits(&listed(), &Map::new(), "openai", "small", "codex").in_parts, "a coding agent reads files in parts");
    }

    #[test]
    fn a_send_is_refused_for_too_many_pictures_a_too_big_file_or_a_blind_model() {
        let picture = json!({"kind": "image", "name": "shot.png", "data_base64": "aGk="});
        let words = |_: &str| 5_000;
        let mut limits = send_limits(&listed(), &Map::new(), "openai", "blind", "ducky");
        let why = refuse_send(std::slice::from_ref(&picture), &limits, &open(), &words).unwrap_err();
        assert_eq!(why, "Model 'blind' does not support images — pick a vision model or remove images.");
        limits.external = true;
        assert!(refuse_send(std::slice::from_ref(&picture), &limits, &open(), &words).is_ok(), "a coding agent sends its own pictures");
        limits.max_images = 1;
        assert_eq!(refuse_send(&[picture.clone(), picture.clone()], &limits, &open(), &words).unwrap_err(), "At most 1 images per message");
        let unknown = send_limits(&listed(), &Map::new(), "openai", "gone", "ducky");
        assert!(!unknown.listed && !unknown.vision);
        assert!(refuse_send(std::slice::from_ref(&picture), &unknown, &open(), &words).is_ok(), "a model the list doesn't know tries");
        let blind = send_limits(&listed(), &Map::new(), "openai", "blind", "ducky");
        assert!(refuse_send(&[picture], &blind, &open(), &words).unwrap_err().starts_with("Model 'blind' does not support images"), "a listed blind model is still refused");
        let file = json!({"kind": "file", "name": "big.js", "text": "x"});
        let small = send_limits(&listed(), &Map::new(), "openai", "small", "ducky");
        assert!(refuse_send(std::slice::from_ref(&file), &small, &open(), &words).unwrap_err().starts_with("big.js is about 5,000 tokens. small holds 1,000 tokens"));
        let counted = |_: &str| -> i64 { panic!("a model that reads in parts never counts") };
        assert!(refuse_send(&[file], &limits, &open(), &counted).is_ok());
    }
}
