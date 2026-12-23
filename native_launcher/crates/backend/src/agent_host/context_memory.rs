//! `backend/agent/context_memory.py`'s compress half: fold a chat's older turns into its
//! rolling summary, by the summary model or mechanically. The meter half (the compacted view,
//! token estimates, `should_compress`, the status) is `agent::turn::meter` and `chat_tools`.
//!
//! Messages are the chat's saved rows as JSON. [`compress`] returns the summary fields to
//! save and the answer; saving the chat is the caller's (the chat store owns that file).

use serde_json::{json, Value};

use crate::skills::memory::estimate_tokens;
use crate::store::pyjson::{pystr, truthy};

const PRUNE_RESULT_CHARS: usize = 160;
/// One summary call reads this much of the turns it folds; a bigger fold is read in order,
/// chunk by chunk, each merged into the digest so far.
const FOLD_CHUNK_CHARS: usize = 24_000;
const FOLD_MAX_CHUNKS: usize = 16;

pub const SUMMARY_SYSTEM: &str = "You compress chat history for an AI coding agent working in UEFN/Verse. \
Write a dense markdown digest that preserves: goals, decisions, file/device paths, \
errors fixed, open TODOs, and user preferences. \
Always carry the original user goal verbatim. \
Carry the current state of files and devices touched so the agent does not re-read them. \
Omit chit-chat and raw code dumps. \
Keep under ~800 words. Do not invent facts.";

fn s(v: &Value) -> String {
    if truthy(v) { pystr(v) } else { String::new() }
}

fn head(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

/// `str(m.get("role") or "?")`.
fn role(m: &Value) -> String {
    match s(&m["role"]) {
        r if r.is_empty() => "?".into(),
        r => r,
    }
}

/// `str(block.get("status", "?"))`: a missing key is "?", a present one is printed as is.
fn status(block: &Value) -> String {
    block.get("status").map_or_else(|| "?".into(), pystr)
}

/// Tool-call blocks that name a tool.
fn tool_calls(m: &Value) -> impl Iterator<Item = &Value> {
    m["blocks"].as_array().into_iter().flatten().filter(|b| b["type"] == "tool_call" && truthy(&b["name"]))
}

/// The message's text, trimmed, when it is a non-blank string.
fn text_of(m: &Value) -> Option<&str> {
    m["content"].as_str().map(str::trim).filter(|t| !t.is_empty())
}

/// `_snap_boundary`: the live tail never starts on a tool result (call and result together).
pub fn snap_boundary(messages: &[Value], through: i64) -> usize {
    let mut at = through.clamp(0, messages.len() as i64) as usize;
    while at < messages.len() && s(&messages[at]["role"]) == "tool" {
        at += 1;
    }
    at
}

/// `_slice_for_summary`: the turns past `through` that fall out of the kept tail.
pub fn slice_for_summary(messages: &[Value], through: i64, keep: i64) -> &[Value] {
    let end = snap_boundary(messages, (messages.len() as i64 - keep).max(0));
    let start = through.clamp(0, end as i64) as usize;
    &messages[start..end]
}

/// `mechanical_digest`: a line per message text and per tool call, the last `max_lines`.
pub fn mechanical_digest(messages: &[Value], max_lines: usize) -> String {
    let mut parts = Vec::new();
    for m in messages {
        if let Some(text) = text_of(m) {
            parts.push(format!("{}: {}", role(m), head(text, 240)));
        }
        for block in tool_calls(m) {
            parts.push(format!("tool {}: {}", pystr(&block["name"]), status(block)));
        }
    }
    let from = parts.len().saturating_sub(max_lines);
    format!("Earlier conversation (mechanical digest):\n{}", parts[from..].join("\n"))
}

/// `_original_user_goal`: the first user text, at most 2000 characters.
pub fn original_user_goal(messages: &[Value]) -> String {
    messages.iter().filter(|m| s(&m["role"]) == "user").find_map(text_of).map(|t| head(t, 2000)).unwrap_or_default()
}

/// `_prune_tool_results_for_summary`: long string tool results cut, in a copy.
pub fn prune_tool_results(messages: &[Value]) -> Vec<Value> {
    messages
        .iter()
        .map(|m| {
            let mut m = m.clone();
            for block in m.get_mut("blocks").and_then(Value::as_array_mut).into_iter().flatten() {
                if let Some(Value::String(data)) = block.get_mut("result").and_then(|r| r.as_object_mut()).and_then(|r| r.get_mut("data")) {
                    if data.chars().count() > PRUNE_RESULT_CHARS {
                        *data = head(data, PRUNE_RESULT_CHARS) + "…[pruned]";
                    }
                }
            }
            m
        })
        .collect()
}

/// `_format_messages_for_llm`: role headings, text and tool stubs, cut at `max_chars`.
pub fn format_for_llm(messages: &[Value], max_chars: usize) -> String {
    let mut parts = Vec::new();
    for m in messages {
        if let Some(text) = text_of(m) {
            parts.push(format!("## {}\n{}", role(m), head(text, 4000)));
        }
        let tools: Vec<String> = tool_calls(m)
            .take(40)
            .map(|block| {
                let mut stub = format!("- {} ({})", pystr(&block["name"]), status(block));
                if let Some(data) = block["result"].as_object().and_then(|r| r.get("data")).and_then(Value::as_str) {
                    stub += &format!(": {}", head(data, 120));
                }
                stub
            })
            .collect();
        if !tools.is_empty() {
            parts.push(format!("tools:\n{}", tools.join("\n")));
        }
    }
    let text = parts.join("\n\n");
    if text.chars().count() > max_chars {
        return head(&text, max_chars.saturating_sub(20)) + "\n…[truncated]";
    }
    text
}

/// `_fold_chunks`: consecutive runs whose formatted text fits one summary call; past
/// `FOLD_MAX_CHUNKS` the chunks grow instead, so a huge fold costs at most that many calls.
pub fn fold_chunks(messages: &[Value]) -> Vec<&[Value]> {
    let sizes: Vec<usize> = messages.iter().map(|m| format_for_llm(std::slice::from_ref(m), usize::MAX).chars().count() + 2).collect();
    let limit = FOLD_CHUNK_CHARS.max(sizes.iter().sum::<usize>().div_ceil(FOLD_MAX_CHUNKS));
    let (mut chunks, mut start, mut used) = (Vec::new(), 0, 0);
    for (i, size) in sizes.iter().enumerate() {
        if i > start && used + size > limit {
            chunks.push(&messages[start..i]);
            (start, used) = (i, 0);
        }
        used += size;
    }
    if start < messages.len() {
        chunks.push(&messages[start..]);
    }
    chunks
}

/// The user text of one summary call: the goal, the digest so far, the new turns.
pub fn digest_prompt(goal: &str, digest: &str, chunk: &[Value]) -> String {
    let mut parts = Vec::new();
    if !goal.trim().is_empty() {
        parts.push(format!("## Original user goal (carry verbatim)\n{}", goal.trim()));
    }
    if !digest.trim().is_empty() {
        parts.push(format!("## Existing digest (merge / update)\n{}", head(digest.trim(), 6000)));
    }
    parts.push(format!("## New turns to fold in\n{}", format_for_llm(chunk, FOLD_CHUNK_CHARS * FOLD_MAX_CHUNKS)));
    parts.push("Return ONLY the updated digest markdown.".into());
    parts.join("\n\n")
}

/// `_llm_digest`: the slice folded chunk by chunk into `prior` by the summary model.
pub async fn llm_digest(prior: &str, slice: &[Value], goal: &str, model: &str) -> Result<String, String> {
    let mut digest = prior.to_string();
    let chunks = fold_chunks(slice);
    let chunks = if chunks.is_empty() { vec![&slice[..0]] } else { chunks };
    for chunk in chunks {
        let (folded, _) = crate::workflows::llm::complete(model, SUMMARY_SYSTEM, &digest_prompt(goal, &digest, chunk), &[]).await?;
        if !folded.trim().is_empty() {
            digest = folded.trim().to_string();
        }
    }
    Ok(digest)
}

/// `_resolve_summary_model`'s pick: `memory_summary_model`, else `voice_model`, else the
/// gateway's default ("").
pub fn summary_model(settings: &serde_json::Map<String, Value>) -> String {
    ["memory_summary_model", "voice_model"].iter().map(|k| settings.get(*k).map(s).unwrap_or_default().trim().to_string()).find(|m| !m.is_empty()).unwrap_or_default()
}

/// `_maybe_extract_durable`'s notes: up to 3 bullets naming a convention, path or rule.
pub fn durable_bullets(digest: &str) -> Vec<String> {
    const KEYS: [&str; 7] = ["convention", "standard", "path", "device", "always", "never", "prefer"];
    digest
        .lines()
        .map(str::trim)
        .filter(|ln| {
            let mut c = ln.chars();
            matches!(c.next(), Some('-' | '*')) && c.next().is_some_and(char::is_whitespace) && KEYS.iter().any(|k| ln.to_lowercase().contains(k))
        })
        .take(3)
        .map(String::from)
        .collect()
}

/// The project memory entry a ducky's lasting notes go to. Python named it
/// `agent/<ducky>/session-notes`, which memory refuses (one nesting level only), so its
/// save failed quietly; this is the same place one level up.
pub fn durable_entry(ducky_name: &str) -> Result<String, String> {
    let who = crate::skills::memory::slugify_entry_name(ducky_name)?.replace('/', "-");
    Ok(format!("agent/{who}-session-notes"))
}

/// A ducky's notes entry takes no more once it holds this many: a model words the same rule
/// anew at every shortening, and an entry that only grows is one nobody reads.
const DURABLE_MAX: usize = 40;

/// `_maybe_extract_durable`: the digest's lasting notes ([`durable_bullets`]) added to the
/// ducky's [`durable_entry`] in `project_root`'s memory, each note once however often the
/// chat is shortened, up to [`DURABLE_MAX`]. No ducky name, no project or no note: nothing.
/// Answers how many it added.
pub async fn save_durable(store: &crate::store::Store, digest: &str, ducky_name: &str, project_root: &str) -> Result<usize, String> {
    use crate::skills::memory::{append_entry, read_entry};
    let who = ducky_name.trim();
    if who.is_empty() || project_root.trim().is_empty() {
        return Ok(0);
    }
    let notes = durable_bullets(digest);
    if notes.is_empty() {
        return Ok(0);
    }
    let name = durable_entry(who)?;
    let kept = read_entry(store, &name, project_root).await?.map(|e| pystr(&e["content"])).unwrap_or_default();
    let room = DURABLE_MAX.saturating_sub(kept.lines().filter(|line| !line.trim().is_empty()).count());
    let new: Vec<String> = notes.into_iter().filter(|note| !kept.lines().any(|line| line.trim() == note.as_str())).take(room).collect();
    if new.is_empty() {
        return Ok(0);
    }
    append_entry(store, &name, &new.join("\n"), who, &format!("Durable notes auto-extracted for {who}"), project_root).await?;
    Ok(new.len())
}

/// A chat's summary state, as saved on it.
pub struct Summary {
    pub text: String,
    pub through: i64,
    pub tokens: i64,
}

/// `compress_conversation`: `should` is `should_compress(conv, force=False)`, `model` the
/// summary model (`None`: mechanical only). `Ok((None, answer))` when nothing is folded;
/// else the new summary to save.
pub async fn compress(messages: &[Value], keep: i64, prior: &Summary, should: bool, force: bool, model: Option<&str>) -> (Option<Summary>, Value) {
    let unchanged = |reason: &str| json!({"ok": true, "compressed": false, "reason": reason, "message_count": messages.len(), "context_summary_through": prior.through, "context_summary_tokens": prior.tokens});
    if !should && !force {
        return (None, unchanged("under_threshold"));
    }
    let slice = slice_for_summary(messages, prior.through, keep);
    if slice.is_empty() && !force {
        return (None, unchanged("nothing_new"));
    }
    let goal = original_user_goal(messages);
    let pruned = prune_tool_results(slice);
    let mut digest = String::new();
    let mut method = "mechanical";
    if let (Some(model), false) = (model, pruned.is_empty()) {
        if let Ok(text) = llm_digest(&prior.text, &pruned, &goal, model).await {
            digest = text.trim().to_string();
            method = "llm";
        }
    }
    if digest.is_empty() {
        let fallback = &messages[..(messages.len() as i64 - keep).max(0) as usize];
        let mut bridge = mechanical_digest(if pruned.is_empty() { fallback } else { &pruned }, 40);
        if !goal.is_empty() {
            bridge = format!("Original goal: {goal}\n\n{bridge}");
        }
        digest = if prior.text.trim().is_empty() { bridge } else { format!("{}\n\n{bridge}", prior.text.trim()).trim().to_string() };
        method = "mechanical";
    }
    let through = snap_boundary(messages, prior.through.max(messages.len() as i64 - keep)) as i64;
    let tokens = estimate_tokens(&digest) as i64;
    let answer = json!({
        "ok": true, "compressed": true, "method": method, "message_count": messages.len(), "kept_live": keep,
        "context_summary_through": through, "context_summary_tokens": tokens, "summary_preview": head(&digest, 400),
    });
    (Some(Summary { text: digest, through, tokens }), answer)
}

/// The parity probe: `{"op": "digest" | "prune" | "format" | "chunks" | "goal" | "durable" |
/// "slice" | "compress", "messages", ...}`; `compress` is mechanical only.
pub async fn probe(body: &Value) -> Value {
    let messages = body["messages"].as_array().cloned().unwrap_or_default();
    let num = |k: &str| crate::store::pyjson::int(&body[k]);
    match s(&body["op"]).as_str() {
        "digest" => json!(mechanical_digest(&messages, if body["max_lines"].is_null() { 40 } else { num("max_lines").max(0) as usize })),
        "prune" => json!(prune_tool_results(&messages)),
        "format" => json!(format_for_llm(&messages, if body["max_chars"].is_null() { 24_000 } else { num("max_chars").max(0) as usize })),
        "chunks" => json!(fold_chunks(&messages).iter().map(|c| c.len()).collect::<Vec<_>>()),
        "goal" => json!(original_user_goal(&messages)),
        "durable" => json!(durable_bullets(&s(&body["digest"]))),
        "prompt" => json!(digest_prompt(&s(&body["goal"]), &s(&body["digest"]), &messages)),
        "slice" => json!(slice_for_summary(&messages, num("through"), num("keep")).len()),
        "compress" => {
            let prior = Summary { text: s(&body["summary"]), through: num("through"), tokens: num("tokens") };
            let (saved, answer) = compress(&messages, num("keep"), &prior, truthy(&body["should"]), truthy(&body["force"]), None).await;
            json!({"answer": answer, "summary": saved.map(|s| s.text)})
        }
        other => json!({"error": format!("unknown op {other:?}")}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turns() -> Vec<Value> {
        vec![
            json!({"role": "user", "content": " build a tower "}),
            json!({"role": "assistant", "content": "ok", "blocks": [{"type": "tool_call", "name": "spawn", "result": {"data": "x".repeat(200)}}]}),
            json!({"role": "tool", "content": "done"}),
            json!({"role": "user", "content": "thanks"}),
        ]
    }

    #[test]
    fn the_digest_and_slice_keep_calls_with_results() {
        let m = turns();
        assert_eq!(mechanical_digest(&m, 2), "Earlier conversation (mechanical digest):\ntool: done\nuser: thanks");
        assert_eq!(slice_for_summary(&m, 0, 2).len(), 3);
        assert_eq!(original_user_goal(&m), "build a tower");
        let pruned = prune_tool_results(&m);
        assert!(pruned[1]["blocks"][0]["result"]["data"].as_str().unwrap().ends_with("…[pruned]"));
        assert_eq!(format_for_llm(&m, 30), format!("{}\n…[truncated]", head(&format_for_llm(&m, usize::MAX), 10)));
        assert_eq!(fold_chunks(&m).len(), 1);
        assert_eq!(durable_bullets("- always use paths\n* nope\n-x path"), vec!["- always use paths"]);
    }

    #[test]
    fn a_duckys_notes_entry_is_one_level_deep() {
        assert_eq!(durable_entry("Verse Coder").unwrap(), "agent/verse-coder-session-notes");
        assert!(crate::skills::memory::slugify_entry_name(&durable_entry("a/b").unwrap()).is_ok());
        assert!(durable_entry("  ").is_err());
    }
}
