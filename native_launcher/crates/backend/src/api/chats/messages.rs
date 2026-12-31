//! A chat's messages as the rows the chat view draws (`chat_rows.py::_messages_to_ui`
//! under `panel_chats/messages.py`): a page of rows, one tool row's whole result, and
//! one tool row's file edits with their texts.
//!
//! A chat with a turn running shows that turn as in progress: its pending tools are one
//! row each and it is never "interrupted".
//!
//! Saved attachments come back as the chat draws them ([`with_media`]: a picture's or
//! video's URL, checked against the ignore rules).
//!
//! ponytail: a tool row saved before edits were stored with it gets no file edit: that one
//! is still worked out from the editor's file cache and history by the Python backend.

use std::collections::HashSet;
use std::sync::Arc;

use serde_json::{json, Value};

use super::groups::{arg, refused};
use super::{float, int, pystr, sidebar, text, truthy, Api, Fields, Sidebar};
use crate::store::pyjson::{dumps, dumps_head};

/// Row id = message index * this + row index within the message, so a page knows its
/// ids without converting the messages before it.
const ROW_ID_STEP: i64 = 1 << 32;
/// A tool card's preview; past it the card asks `load_tool_result` for the rest.
const TOOL_RESULT_CAP: usize = 8_000;
/// A file edit's before and after texts travel with its row only when they are this
/// small together; a bigger one is asked for when its diff is opened.
const FILE_EDIT_INLINE_CHARS: usize = 4_000;
/// A dot's card shows one line of the message.
const PROMPT_CHARS: usize = 160;

/// `_tool_result_text`: what a tool card shows as the result.
fn result_text(result: &Value) -> String {
    if !truthy(result) {
        return String::new();
    }
    match ["data", "error"].iter().find(|key| truthy(&result[**key])) {
        Some(key) => pystr(&result[*key]),
        None => dumps(result),
    }
}

fn author(message: &Value) -> Option<Value> {
    let author = message.get("author").filter(|author| author.is_object() && truthy(author))?;
    let field = |name: &str| text(&author[name]).trim().to_string();
    Some(json!({
        "name": field("name"),
        "member_conv_id": field("member_conv_id"),
        "tts_voice": field("tts_voice"),
        "tts_speed": float(&author["tts_speed"]).unwrap_or(0.0),
        "color": field("color"),
        "profile_id": field("profile_id"),
    }))
}

/// The chat's running turn, when it has one: the live run ids and the last message's index.
struct Live {
    runs: HashSet<String>,
    last: i64,
}

impl Live {
    fn now(conv_id: &str, count: i64) -> Option<Self> {
        use crate::agent::turn::state::RUNS;
        RUNS.is_running(conv_id).then(|| Live { runs: RUNS.live_run_ids(), last: count - 1 })
    }

    /// A checkpoint of the running turn: by its run id, or the last message without one.
    fn holds(live: Option<&Live>, index: i64, message: &Value) -> bool {
        let Some(live) = live.filter(|_| truthy(&message["incomplete"])) else { return false };
        match message["run_id"].as_str().filter(|run| !run.is_empty()) {
            Some(run) => live.runs.contains(run),
            None if truthy(&message["run_id"]) => false,
            None => index == live.last,
        }
    }
}

/// `dumps(args)` as the call row shows it: 120 characters at most (117 and "..."). Only the
/// head is written out: a 5 MB file write is never a 5 MB string cut to a line.
fn preview(args: &Value) -> String {
    // 121 characters are never more than 484 bytes, so a longer text is cut here too.
    let head = dumps_head(args, 121 * 4);
    let head = String::from_utf8_lossy(&head);
    if head.chars().count() > 120 { head.chars().take(117).collect::<String>() + "..." } else { head.into_owned() }
}

/// A row whose tool card is `tool`, moved in (`json!` would copy it).
fn with_tool(mut row: Value, tool: Value) -> Value {
    row["tool"] = tool;
    row
}

/// A tool call's two rows: the call, then how it ended. One row for a tool still running.
/// The block is used up: its arguments are copied once (the call row's), its result and
/// edits move into the rows.
fn tool_rows(mut block: Value, id: i64, in_flight: bool, out: &mut Vec<Value>) -> i64 {
    let name = block.get_mut("name").map_or(json!("?"), Value::take);
    let args = Some(block["arguments"].take()).filter(truthy).unwrap_or_else(|| json!({}));
    let line = format!("⚙ {}({})", pystr(&name), preview(&args));
    let call_id = text(&block["id"]);
    // A quick helper's own steps and answer ride on the call that sent it.
    let helper = Some(block["helper"].take()).filter(Value::is_object);
    let card = |arguments: Value, status: &Value| {
        let mut card = json!({"id": call_id, "name": name, "status": status});
        card["arguments"] = arguments;
        if let Some(helper) = &helper {
            card["helper"] = helper.clone();
        }
        card
    };
    let status = block.get("status").cloned().unwrap_or(json!("?"));
    let call_row = json!({"id": id, "role": "tool", "text": line});
    if in_flight && status == "pending" {
        out.push(with_tool(call_row, card(args, &json!("pending"))));
        return 1;
    }
    out.push(with_tool(call_row, card(args.clone(), &json!("pending"))));
    let ms = int(&block["duration_ms"]);
    let result = if block["result"].is_object() { block["result"].take() } else { json!({}) };
    let mut done = card(args, &status);
    done["durationMs"] = json!(ms);
    done["result"] = Value::String(result_text(&result));
    done["hint"] = json!(text(&result["hint"]));
    let exit_code = result.get("exit_code").unwrap_or(&block["exit_code"]);
    if exit_code.is_i64() || exit_code.is_u64() {
        done["exitCode"] = exit_code.clone();
    }
    if block["llm_tokens"].as_i64().is_some_and(|tokens| tokens > 0) {
        done["llmTokens"] = block["llm_tokens"].clone();
    }
    match (block["file_edits"].take(), block["file_edit"].take()) {
        (Value::Array(many), _) => {
            if let Some(first) = many.first() {
                done["fileEdit"] = first.clone();
            }
            done["fileEdits"] = Value::Array(many);
        }
        (_, one @ Value::Object(_)) => done["fileEdit"] = one,
        _ => {} // an edit saved without its texts: see the module note
    }
    let role = if status == "success" { "success" } else { "error" };
    let done_row = json!({"id": id + 1, "role": role, "text": format!("{line} · {} · {ms}ms", pystr(&status))});
    out.push(with_tool(done_row, done));
    2
}

/// One stored message as its rows, in order. The message is used up: its texts, arguments
/// and results move into the rows (Dec 11 2026: a whole-chat load held every message and
/// up to three copies of each call's arguments at once).
fn convert(index: i64, mut message: Value, live: Option<&Live>) -> Vec<Value> {
    let mut out = Vec::new();
    let mut id = index * ROW_ID_STEP;
    let role = message.get("role").cloned().unwrap_or(json!("user"));
    let pictures = match message.get_mut("attachments").map(Value::take) {
        Some(Value::Array(pictures)) if !pictures.is_empty() => Some(Value::Array(pictures.into_iter().map(|one| if one.is_object() { one } else { json!({}) }).collect())),
        _ => None,
    };
    if role == "user" {
        let said = message.get_mut("text").map(Value::take).or_else(|| message.get_mut("content").map(Value::take)).unwrap_or(json!(""));
        let mut row = json!({"id": id, "role": "user"});
        row["text"] = said;
        if let Some(pictures) = pictures {
            row["attachments"] = pictures;
        }
        return vec![row];
    }
    if role != "assistant" {
        return out;
    }
    let in_flight = Live::holds(live, index, &message);
    let blocks = match message.get_mut("blocks").map(Value::take) {
        Some(Value::Array(blocks)) => blocks,
        _ => Vec::new(),
    };
    for block in blocks {
        if block["type"] == "tool_call" {
            id += tool_rows(block, id, in_flight, &mut out);
            continue;
        }
        let said = text(&block["text"]);
        let row = match block["type"].as_str() {
            _ if said.trim().is_empty() => continue,
            // Per-step reasoning, shown between the tools.
            Some("thinking") => {
                let mut row = json!({"id": id, "role": "assistant", "text": "", "thinking": said});
                let ms = {
                    let d = int(&block["duration_ms"]);
                    if d > 0 { d } else { int(&block["durationMs"]) }
                };
                if ms > 0 {
                    row["thinkingDurationMs"] = json!(ms);
                }
                row
            }
            // What the model said between tool calls, kept in order.
            Some("text") => json!({"id": id, "role": "assistant", "text": said}),
            // A message the person sent into this turn, where it landed.
            Some("user") => json!({"id": id, "role": "user", "text": said, "steered": true}),
            _ => continue,
        };
        out.push(row);
        id += 1;
    }
    let content = message.get_mut("content").map(Value::take).unwrap_or(json!(""));
    let thinking = message["thinking"].as_str().filter(|thinking| !thinking.trim().is_empty());
    let shown = truthy(&content) || pictures.is_some() || thinking.is_some();
    let incomplete = truthy(&message["incomplete"]);
    if !shown && !incomplete {
        return out;
    }
    // A turn that crashed with nothing of its own to say still shows that it was interrupted.
    let mut row = json!({"id": id, "role": "assistant"});
    row["text"] = if shown { content } else { json!("") };
    if shown {
        if let Some(pictures) = pictures {
            row["attachments"] = pictures;
        }
        if let Some(thinking) = thinking {
            row["thinking"] = json!(thinking);
            let ms = {
                let d = int(&message["thinking_duration_ms"]);
                if d > 0 { d } else { int(&message["thinkingDurationMs"]) }
            };
            if ms > 0 {
                row["thinkingDurationMs"] = json!(ms);
            }
        }
        // Walkthroughs this message offers as buttons.
        let tours: Vec<String> = message["tours"].as_array().into_iter().flatten().map(pystr).filter(|tour| !tour.trim().is_empty()).collect();
        if message["tours"].as_array().is_some_and(|tours| !tours.is_empty()) {
            row["tours"] = json!(tours);
        }
    }
    if let Some(author) = author(&message) {
        row["author"] = author;
    }
    if incomplete {
        // A running turn is not interrupted; with nothing of its own it still says so (false).
        if !in_flight || !shown {
            if let Some(error) = message["error"].as_str().filter(|error| !error.trim().is_empty()) {
                row["error"] = json!(error);
            }
            row["incomplete"] = json!(!in_flight);
        }
        row["checkpoint"] = json!(true);
        row["run_id"] = message["run_id"].clone();
        row["live_run"] = json!(in_flight);
    }
    out.push(row);
    out
}

/// `_cap_tool_results`: a long result is cut, with its whole size.
fn cap_result(tool: &mut Value) {
    let Some(result) = tool["result"].as_str().filter(|result| result.len() > TOOL_RESULT_CAP) else { return };
    if result.chars().count() > TOOL_RESULT_CAP {
        let (cut, bytes) = (result.chars().take(TOOL_RESULT_CAP).collect::<String>(), result.len());
        tool["result"] = json!(cut);
        tool["resultTruncated"] = json!(true);
        tool["resultBytes"] = json!(bytes);
    }
}

fn without_texts(edit: &mut Value) {
    let size = |side: &Value| side.as_str().map_or(0, |side| side.chars().count());
    if edit.is_object() && size(&edit["before"]) + size(&edit["after"]) > FILE_EDIT_INLINE_CHARS {
        edit["before"] = json!("");
        edit["after"] = json!("");
        edit["contentOmitted"] = json!(true);
    }
}

/// A row as `load_messages` sends it: a long tool result and big file edits cut.
fn cut(row: &mut Value) {
    if let Some(tool) = row.get_mut("tool").filter(|tool| tool.is_object()) {
        cap_result(tool);
        trim_edits(tool);
    }
}

/// `_trim_file_edits`: big edits go as their path and line counts.
fn trim_edits(tool: &mut Value) {
    let first = match tool.get_mut("fileEdits").and_then(Value::as_array_mut).filter(|many| !many.is_empty()) {
        Some(many) => {
            many.iter_mut().for_each(without_texts);
            Some(many[0].clone())
        }
        None => None,
    };
    match (first, tool.get_mut("fileEdit").filter(|one| one.is_object())) {
        (Some(first), Some(one)) => *one = first, // the first edit is sent under both names
        (None, Some(one)) => without_texts(one),
        _ => {}
    }
}

impl Sidebar<'_> {
    /// The `limit` newest rows before `before` (every row without them), opening only
    /// the messages they come from. Nothing for a chat that is not this account's.
    /// `live`: a running turn shows as running (else every turn is read as ended).
    /// `full`: whole tool results and edits; else each row is [`cut`] as it is made, so a
    /// whole-chat load never holds every whole result at once.
    async fn rows(&self, conv_id: &str, before: Option<i64>, limit: Option<i64>, live: bool, full: bool) -> Result<Vec<Value>, String> {
        let live = match live {
            true => Live::now(conv_id, self.chats.messages_range(self.who.clone(), conv_id.to_string(), 0, Some(0)).await.map_err(super::failed)?.1),
            false => None,
        };
        let range = |start: i64, stop: Option<i64>| async move {
            self.chats.messages_range(self.who.clone(), conv_id.to_string(), start, stop).await.map_err(super::failed)
        };
        let stop = before.map(|before| (before.div_euclid(ROW_ID_STEP) + 1).max(0));
        let rows = |got: Vec<(i64, Value)>| {
            let rows = got.into_iter().flat_map(|(seq, message)| convert(seq, message, live.as_ref()));
            let kept = rows.filter(|row| before.is_none_or(|before| row["id"].as_i64().unwrap_or(0) < before));
            kept.map(|mut row| {
                if !full {
                    cut(&mut row);
                }
                row
            })
            .collect::<Vec<_>>()
        };
        let Some(limit) = limit.filter(|limit| *limit > 0).map(|limit| limit as usize) else { return Ok(rows(range(0, stop).await?.0)) };
        // From the newest back, until the page is full: one agent turn can fill it and be
        // megabytes, so a fixed number of messages opened most of a long chat (Dec 24 2026).
        let count = range(0, Some(0)).await?.1;
        let mut start = stop.map_or(count, |stop| stop.min(count));
        let (mut page, mut step) = (Vec::new(), 4);
        while start > 0 && page.len() < limit {
            let older = (start - step).max(0);
            let mut got = rows(range(older, Some(start)).await?.0);
            got.append(&mut page);
            (page, start, step) = (got, older, step * 2);
        }
        Ok(page.split_off(page.len().saturating_sub(limit)))
    }

    /// The tool card of one row; the refusal when the chat or the row has none.
    async fn tool(&self, args: &Fields, missing: &str, live: bool) -> Result<Result<Value, Value>, String> {
        let conv_id = arg(args, "conv_id");
        if self.chat(&conv_id).await?.is_none() {
            return Ok(Err(refused("Chat not found")));
        }
        let row_id = args.get("row_id").map_or(0, int);
        let rows = self.rows(&conv_id, Some(row_id + 1), Some(1), live, true).await?;
        Ok(match rows.last().filter(|row| row["id"] == row_id && row["tool"].is_object()) {
            Some(row) => Ok(row["tool"].clone()),
            None => Err(refused(missing)),
        })
    }

    /// The stored edits of tool call `call_id`, newest messages first (a running turn's
    /// checkpoint is the last message). None when no tool call has that id.
    async fn call_edits(&self, conv_id: &str, call_id: &str) -> Result<Option<Vec<Value>>, String> {
        let range = |start: i64, stop: Option<i64>| async move {
            self.chats.messages_range(self.who.clone(), conv_id.to_string(), start, stop).await.map_err(super::failed)
        };
        let (mut end, mut want) = (range(0, Some(0)).await?.1, 16);
        while end > 0 {
            let start = (end - want).max(0);
            let got = range(start, Some(end)).await?.0;
            if let Some(edits) = newest_call_edits(got.iter().map(|(_, message)| message), call_id) {
                return Ok(Some(edits));
            }
            (end, want) = (start, want * 4);
        }
        Ok(None)
    }
}

/// A tool's edits: `many` (the objects in it), else `one`.
fn edit_list(many: &Value, one: &Value) -> Vec<Value> {
    let mut edits: Vec<Value> = many.as_array().into_iter().flatten().filter(|edit| edit.is_object()).cloned().collect();
    if edits.is_empty() && one.is_object() {
        edits.push(one.clone());
    }
    edits
}

/// The edits of the newest tool call block with id `call_id` in `messages` (oldest first).
fn newest_call_edits<'a>(messages: impl DoubleEndedIterator<Item = &'a Value>, call_id: &str) -> Option<Vec<Value>> {
    messages.rev().find_map(|message| {
        let blocks = message["blocks"].as_array()?;
        let block = blocks.iter().rev().find(|block| block["type"] == "tool_call" && text(&block["id"]) == call_id)?;
        Some(edit_list(&block["file_edits"], &block["file_edit"]))
    })
}

/// A page of a chat's rows: the `limit` newest, or the `limit` before `before_id`; the
/// whole chat without either. Long tool results and big file edits are cut unless
/// `full_results`.
pub async fn load_messages(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let sidebar = sidebar(&api).await?;
    let number = |name: &str| args.get(name).filter(|value| !value.is_null()).map(int);
    let conv_id = arg(&args, "conv_id");
    let full = args.get("full_results").is_some_and(truthy);
    let rows = sidebar.rows(&conv_id, number("before_id"), number("limit"), true, full).await?;
    if number("before_id").is_none() {
        // A window that opens the chat mid-turn missed the turn's start: tell it which AI runs it.
        api.publish(crate::agent::turn::state::RUNS.turn_ai(&conv_id).into_iter().collect());
    }
    Ok(Value::Array(with_media(&api, &conv_id, rows).await))
}

/// The person's messages among one stored message's rows: each row's id and the start of its
/// text. The rows are [`convert`]'s, so an id is always the one `load_messages` gives.
fn prompts(index: i64, message: Value, live: Option<&Live>) -> Vec<Value> {
    let rows = convert(index, message, live).into_iter().filter(|row| row["role"] == "user");
    rows.map(|row| json!({"id": row["id"], "text": text(&row["text"]).chars().take(PROMPT_CHARS).collect::<String>()})).collect()
}

/// Every message the person sent in this chat, oldest first: the chat's dots, also for the
/// part of a long chat that isn't loaded.
pub async fn load_chat_turns(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let sidebar = sidebar(&api).await?;
    let conv_id = arg(&args, "conv_id");
    let count = sidebar.chats.messages_range(sidebar.who.clone(), conv_id.clone(), 0, Some(0)).await.map_err(super::failed)?.1;
    let live = Live::now(&conv_id, count);
    let pick = move |seq, message| prompts(seq, message, live.as_ref());
    Ok(Value::Array(sidebar.chats.messages_pick(sidebar.who.clone(), conv_id, pick).await.map_err(super::failed)?))
}

/// The rows' saved attachments as the chat draws them (`hydrate_attachment_dicts(display=True)`):
/// a picture's or video's `media_url`, a video's `abs_path`. The rows are this account's chat
/// (`messages_range` reads only its own), so its files may open.
async fn with_media(api: &Api, conv_id: &str, rows: Vec<Value>) -> Vec<Value> {
    if !rows.iter().any(|row| row["attachments"].as_array().is_some_and(|a| !a.is_empty())) {
        return rows;
    }
    let fields = match api.repos.settings().await {
        Ok(settings) => settings.load_fields().await.unwrap_or_default(),
        Err(_) => Default::default(),
    };
    let Ok(policy) = crate::files::ignore::IgnorePolicy::from_settings(&fields, Vec::new()) else { return rows };
    // Only the attachments go to the blocking task: one that fails leaves them as stored.
    // Dec 10 2026: a copy of every row was kept for that (118 MB over six whole-chat loads).
    let mut rows = rows;
    let stored: Vec<(usize, Vec<Value>)> = rows
        .iter_mut()
        .enumerate()
        .filter_map(|(at, row)| row.get_mut("attachments").and_then(Value::as_array_mut).filter(|atts| !atts.is_empty()).map(|atts| (at, std::mem::take(atts))))
        .collect();
    let conv_id = conv_id.to_string();
    let shown = tokio::task::spawn_blocking({
        let stored = stored.clone();
        move || {
            stored.into_iter().map(|(at, atts)| (at, atts.iter().map(|att| crate::files::media::hydrate_attachment(att, &conv_id, true, true, &policy)).collect())).collect()
        }
    })
    .await
    .unwrap_or(stored);
    for (at, atts) in shown {
        rows[at]["attachments"] = Value::Array(atts);
    }
    rows
}

/// The whole result of one tool row that `load_messages` cut.
pub async fn load_tool_result(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    Ok(match sidebar(&api).await?.tool(&args, "No tool result in that row", false).await? {
        Ok(tool) => json!({"ok": true, "result": text(&tool["result"])}),
        Err(refusal) => refusal,
    })
}

/// One tool row's file edits with their before and after texts. A card the running turn
/// pushed has no row id yet: it asks by `tool_call_id` (its edits came without texts).
pub async fn load_tool_file_edits(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    const MISSING: &str = "No file edit in that row";
    let sidebar = sidebar(&api).await?;
    let call_id = arg(&args, "tool_call_id");
    let edits = if args.get("row_id").is_some_and(Value::is_number) || call_id.is_empty() {
        // Numbered as load_messages numbered the page: a running turn's pending tools are one row.
        match sidebar.tool(&args, MISSING, true).await? {
            Ok(tool) => edit_list(&tool["fileEdits"], &tool["fileEdit"]),
            Err(refusal) => return Ok(refusal),
        }
    } else {
        let conv_id = arg(&args, "conv_id");
        if sidebar.chat(&conv_id).await?.is_none() {
            return Ok(refused("Chat not found"));
        }
        sidebar.call_edits(&conv_id, &call_id).await?.unwrap_or_default()
    };
    Ok(if edits.is_empty() { refused(MISSING) } else { json!({"ok": true, "fileEdits": edits}) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_turn_becomes_its_rows_and_big_results_and_edits_are_cut() {
        let turn = json!({"role": "assistant", "content": "", "incomplete": true, "error": " ", "blocks": [
            {"type": "thinking", "text": "hm"}, {"type": "text", "text": "  "}, "junk",
            {"type": "tool_call", "id": 7, "name": "Write", "arguments": {"path": "é".repeat(200)}, "status": "success",
             "duration_ms": 12.9, "result": {"data": {"n": null}, "exit_code": 0}, "file_edits": [{"before": "a".repeat(4001), "after": ""}]},
            {"type": "user", "text": "wait"},
        ]});
        let mut rows = convert(2, turn, None);
        let ids: Vec<i64> = rows.iter().map(|row| row["id"].as_i64().unwrap() - 2 * ROW_ID_STEP).collect();
        assert_eq!(ids, [0, 1, 2, 3, 4]);
        let call = rows[1]["text"].as_str().unwrap();
        assert!(call.starts_with("⚙ Write({\"path\": \"é") && call.ends_with("...)") && call.chars().count() == "⚙ Write()".chars().count() + 120);
        assert_eq!(rows[2]["text"], format!("{call} · success · 12ms"));
        assert_eq!((&rows[2]["role"], &rows[2]["tool"]["result"], &rows[2]["tool"]["exitCode"]), (&json!("success"), &json!("{'n': None}"), &json!(0)));
        assert_eq!(rows[4], json!({"id": 2 * ROW_ID_STEP + 4, "role": "assistant", "text": "", "incomplete": true, "checkpoint": true, "run_id": null, "live_run": false}));
        trim_edits(&mut rows[2]["tool"]);
        assert_eq!(rows[2]["tool"]["fileEdit"], json!({"before": "", "after": "", "contentOmitted": true}));
        assert_eq!(rows[2]["tool"]["fileEdits"][0], rows[2]["tool"]["fileEdit"]);

        let mut tool = json!({"result": "é".repeat(TOOL_RESULT_CAP + 1)});
        cap_result(&mut tool);
        assert_eq!((tool["result"].as_str().unwrap().chars().count(), &tool["resultBytes"]), (TOOL_RESULT_CAP, &json!(2 * TOOL_RESULT_CAP + 2)));
        assert_eq!(convert(0, json!({"content": "hi"}), None), [json!({"id": 0, "role": "user", "text": "hi"})]);
        assert_eq!(convert(0, json!({"role": "system", "content": "hi"}), None), Vec::<Value>::new());
        assert_eq!(convert(0, json!("junk"), None), [json!({"id": 0, "role": "user", "text": ""})]);
    }

    #[test]
    fn the_persons_messages_keep_the_ids_of_their_rows() {
        let turn = json!({"role": "assistant", "content": "done", "blocks": [
            {"type": "tool_call", "id": "a", "name": "Read", "status": "success", "result": null},
            {"type": "user", "text": "é".repeat(300)},
            {"type": "text", "text": "ok"},
        ]});
        assert_eq!(prompts(3, turn, None), [json!({"id": 3 * ROW_ID_STEP + 2, "text": "é".repeat(PROMPT_CHARS)})]);
        assert_eq!(prompts(4, json!({"role": "user", "text": "hi"}), None), [json!({"id": 4 * ROW_ID_STEP, "text": "hi"})]);
        assert_eq!(prompts(5, json!({"role": "system", "content": "hi"}), None), Vec::<Value>::new());
    }

    #[test]
    fn the_call_line_shows_the_head_of_the_arguments_however_big() {
        let whole = |args: &Value| {
            let line = dumps(args);
            if line.chars().count() > 120 { line.chars().take(117).collect::<String>() + "..." } else { line }
        };
        let k = |n: usize| json!({"k": "a".repeat(n)}); // 9 characters around the a's
        for args in [json!({}), json!({"n": 1.5e-7}), k(111), k(112), json!({"path": "é".repeat(200)}), json!({"p": "😀".repeat(300)}), k(5_000_000)] {
            assert_eq!(preview(&args), whole(&args), "{}", whole(&args));
        }
        assert_eq!(preview(&k(111)).chars().count(), 120);
        assert!(preview(&k(112)).ends_with("..."));
    }

    fn checkpoint(run_id: Value, content: &str) -> Value {
        json!({"role": "assistant", "content": content, "incomplete": true, "run_id": run_id, "error": "Provider disconnected", "blocks": [
            {"type": "tool_call", "id": "a", "name": "Bash", "status": "error", "result": {"exit_code": 1, "data": "tests failed"}},
            {"type": "tool_call", "id": "b", "name": "Bash", "status": "pending"},
        ]})
    }

    #[test]
    fn a_running_turn_shows_its_pending_tool_as_one_row_and_is_not_interrupted() {
        let live = Live { runs: HashSet::from(["run-1".to_string()]), last: 3 };
        let roles = |rows: &[Value]| rows.iter().map(|row| row["role"].as_str().unwrap().to_string()).collect::<Vec<_>>();

        // By its run id, anywhere in the chat; the tool that ended still shows how.
        let rows = convert(1, checkpoint(json!("run-1"), "so far"), Some(&live));
        assert_eq!(roles(&rows), ["tool", "error", "tool", "assistant"]);
        assert_eq!(rows[3], json!({"id": ROW_ID_STEP + 3, "role": "assistant", "text": "so far", "checkpoint": true, "run_id": "run-1", "live_run": true}));
        // With nothing of its own to say, it still says it is not interrupted.
        let rows = convert(1, checkpoint(json!("run-1"), ""), Some(&live));
        assert_eq!((&rows[3]["incomplete"], &rows[3]["live_run"], &rows[3]["error"]), (&json!(false), &json!(true), &json!("Provider disconnected")));

        // Another run's checkpoint, or none running: interrupted, its pending tool failed.
        for (run_id, live) in [(json!("other"), Some(&live)), (json!("run-1"), None), (json!(7), Some(&live))] {
            let rows = convert(1, checkpoint(run_id, "so far"), live);
            assert_eq!(roles(&rows), ["tool", "error", "tool", "error", "assistant"]);
            assert_eq!((&rows[4]["incomplete"], &rows[4]["live_run"], &rows[4]["error"]), (&json!(true), &json!(false), &json!("Provider disconnected")));
        }

        // No run id: only the chat's last message is the running turn.
        assert_eq!(convert(3, checkpoint(json!(null), ""), Some(&live)).len(), 4);
        assert_eq!(convert(2, checkpoint(json!(""), ""), Some(&live)).len(), 5);
    }

    #[test]
    fn a_tool_calls_edits_are_found_by_its_id_in_a_running_or_a_finished_turn() {
        let edit = |path: &str| json!({"path": path, "before": "a".repeat(5000), "after": "b"});
        let chat = [
            json!({"role": "assistant", "blocks": [{"type": "tool_call", "id": "old", "file_edit": edit("stale")}]}),
            json!({"role": "user", "content": "go"}),
            json!({"role": "assistant", "content": "done", "blocks": [
                {"type": "tool_call", "id": "old", "file_edits": [edit("finished"), "junk"], "file_edit": edit("finished")},
                {"type": "tool_call", "id": "read", "result": {"data": "x"}},
            ]}),
            json!({"role": "user", "content": "more"}),
            json!({"role": "assistant", "incomplete": true, "run_id": "r", "blocks": [
                {"type": "tool_call", "id": "live", "status": "success", "file_edit": edit("running")},
                {"type": "tool_call", "id": "next", "status": "pending"},
            ]}),
        ];
        let found = |call_id: &str| newest_call_edits(chat.iter(), call_id);
        assert_eq!(found("live"), Some(vec![edit("running")]));
        // The newest call of that id; the junk among its edits is left out.
        assert_eq!(found("old"), Some(vec![edit("finished")]));
        assert_eq!((found("read"), found("next"), found("nope")), (Some(vec![]), Some(vec![]), None));
    }

    #[test]
    fn thinking_blocks_preserve_optional_duration_ms() {
        let turn = json!({
            "role": "assistant",
            "content": "Final",
            "thinking": "top",
            "thinking_duration_ms": 4200,
            "blocks": [
                {"type": "thinking", "text": "step 1", "duration_ms": 6400},
                {"type": "thinking", "text": "step 2"}
            ]
        });
        let rows = convert(0, turn, None);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0]["thinkingDurationMs"], json!(6400));
        assert!(rows[1].get("thinkingDurationMs").is_none());
        assert_eq!(rows[2]["thinkingDurationMs"], json!(4200));
    }
}
