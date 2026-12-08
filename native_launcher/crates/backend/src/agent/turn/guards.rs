//! What a finished reply is checked for before it is saved (`delegation_guard.py`,
//! `write_claim_guard.py`, and the text checks of `verify_evidence.py`): a coordinator that
//! says it delegated but seated nobody, files claimed but not written, "verified" with no
//! check, and work handed back to the person. Each adds a banner to the reply.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Value};

use super::context::splitlines;
use super::guard::effective_name;
use super::run::ToolRecord;
use crate::store::pyjson::{pystr, truthy};

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("a guard pattern")
}

fn field(value: &Value, key: &str) -> String {
    value.get(key).filter(|v| truthy(v)).map(pystr).unwrap_or_default()
}

fn blocks(message: &Value) -> impl Iterator<Item = &Value> {
    message.get("blocks").and_then(Value::as_array).into_iter().flatten().filter(|b| b.is_object())
}

fn block_text(block: &Value) -> String {
    let text = field(block, "text");
    if text.is_empty() { field(block, "content") } else { text }
}

/// The reply's words: its content and its text blocks.
pub(super) fn reply_text(message: &Value) -> String {
    let mut parts = vec![field(message, "content")];
    parts.extend(blocks(message).filter(|b| b["type"] == "text").map(block_text));
    parts.join("\n")
}

/// The reply with a `⚠ **title:** warning` banner after its content.
fn with_banner(message: &Value, title: &str, warning: &str) -> Value {
    let mut out = message.clone();
    let content = field(message, "content");
    let content = content.trim_end();
    let banner = format!("⚠ **{title}:** {warning}");
    out["content"] = json!(if content.is_empty() { banner } else { format!("{content}\n\n---\n\n{banner}") });
    out
}

// ---- delegation ----------------------------------------------------------------------

pub const DELEGATION_TOOL_NAMES: [&str; 7] = [
    "ducky_spawn_chat",
    "ducky_send_chat_message",
    "ducky_group_create",
    "ducky_group_invite",
    "ducky_group_add_member",
    "ducky_recycle_member",
    "ducky_recycle_subagent",
];
pub const BUILTIN_DUCKY: &str = "builtin_ducky";
pub const BUILTIN_UEFN: &str = "builtin_uefn";

static DELEGATION_CLAIM: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)\b(delegat|specialist|initiated|sending.{0,40}task|spawn_chat|group_invite|underway|routing|handing\s+off)\b")
});
const FAKE_DELEGATION: &str = "This reply talks about delegating but never called a swarm tool (ducky_group_create / ducky_group_invite / ducky_spawn_chat / ducky_send_chat_message) — no specialist was seated. Say \"delegate now\" or switch to a specialist ducky.";

/// `is_delegator_conv`: the chat's details name a swarm tool, or it has Ducky's tools only.
/// `details` is its personality and when-to-use; `toolsets` its built-in tool sets (None:
/// not set).
pub fn is_delegator(details: &str, toolsets: Option<&[String]>) -> bool {
    if !details.trim().is_empty() && DELEGATION_TOOL_NAMES.iter().any(|name| details.contains(name)) {
        return true;
    }
    let ids: BTreeSet<&str> = toolsets.unwrap_or_default().iter().map(|s| s.trim()).filter(|s| !s.is_empty()).collect();
    ids.contains(BUILTIN_DUCKY) && !ids.contains(BUILTIN_UEFN)
}

/// `profile_detail_text`: the personality and when-to-use a role is read from.
pub fn profile_details(personality: &str, when_to_use: &str) -> String {
    [personality.trim(), when_to_use.trim()].into_iter().filter(|p| !p.is_empty()).collect::<Vec<_>>().join("\n")
}

/// `fake_delegation_warning`.
pub fn fake_delegation_warning(delegator: bool, message: &Value, tools_called: &BTreeSet<String>) -> Option<&'static str> {
    if !truthy(message) || !delegator {
        return None;
    }
    let spawned = DELEGATION_TOOL_NAMES.iter().any(|n| tools_called.contains(*n))
        || blocks(message).any(|b| b["type"] == "tool_call" && DELEGATION_TOOL_NAMES.contains(&field(b, "name").as_str()));
    if spawned {
        return None;
    }
    let claims = DELEGATION_CLAIM.is_match(&field(message, "content"))
        || blocks(message).any(|b| b["type"] == "text" && DELEGATION_CLAIM.is_match(&block_text(b)));
    claims.then_some(FAKE_DELEGATION)
}

pub fn append_delegation_warning(message: &Value, warning: &str) -> Value {
    let mut out = with_banner(message, "Delegation not executed", warning);
    out["delegation_warning"] = json!(warning);
    out
}

// ---- files claimed but not written -------------------------------------------------

pub const WRITE_TOOLS: [&str; 5] = ["workspace_write_file", "workspace_edit_file", "workspace_multi_edit", "workspace_replace_lines", "create_project_verse_file"];

static WRITE_CLAIM: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?is)(files were written|the files were written|were written!|sits? in your project|you can verify|##\s*Inventory|\bI (?:wrote|created|added|saved)\b|\b(?:wrote|created|added) the (?:file|device|verse)\b)")
});
static PATH: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?:Content/)?Verse/[A-Za-z0-9_./-]+\.verse|`((?:Content/)?(?:Verse/)?[A-Za-z0-9_./-]+\.verse)`|\]\(((?:Content/)?Verse/[A-Za-z0-9_./-]+\.verse)\)")
});
static WRITE_VERB: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)\b(?:fix(?:ed)?|chang(?:ed|e)|edit(?:ed)?|wr(?:ote|itten)|creat(?:ed|e)|add(?:ed)?|sav(?:ed|e)|updat(?:ed|e)|rewr(?:ote|itten)|patch(?:ed)?|modif(?:ied|y))\b")
});
static NEGATION: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\b(?:left|leave|untouched|unchanged|alone|not|never|didn't|did not|no changes?)\b"));
static INVENTORY: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^\s*#+\s*Inventory"));
const CLAUSE_BREAKS: [&str; 9] = [". ", "; ", "! ", "? ", ", ", " and ", " but ", " — ", " - "];

fn clause_around(text: &str, start: usize, end: usize) -> String {
    let line_start = text[..start].rfind('\n').map_or(0, |at| at + 1);
    let line_end = text[end..].find('\n').map_or(text.len(), |at| end + at);
    let (before, after) = (&text[line_start..start], &text[end..line_end]);
    let cut = CLAUSE_BREAKS.iter().map(|b| before.rfind(b).map_or(0, |at| at + b.len())).max().unwrap_or(0);
    let stop = CLAUSE_BREAKS.iter().filter_map(|b| after.find(b)).min().unwrap_or(after.len());
    format!("{} {}", &before[cut..], &after[..stop])
}

fn in_inventory(text: &str, pos: usize) -> bool {
    let heading = splitlines(&text[..pos]).into_iter().rfind(|line| line.trim_start().starts_with('#')).unwrap_or_default();
    INVENTORY.is_match(heading)
}

fn is_write_claim(text: &str, start: usize, end: usize) -> bool {
    if in_inventory(text, start) {
        return true;
    }
    let clause = clause_around(text, start, end);
    WRITE_VERB.is_match(&clause) && !NEGATION.is_match(&clause)
}

pub fn normalize_rel(path: &str) -> String {
    let p = path.trim().replace('\\', "/");
    let p = p.trim_start_matches('/');
    let p = if p.to_lowercase().starts_with("content/") { &p[8..] } else { p };
    p.to_lowercase()
}

/// `write_path_from_tool`: the path a write tool (or a `ducky_call_tool` of one) wrote.
pub fn write_path_from_tool(name: &str, arguments: &Value) -> String {
    let empty = json!({});
    let args = if arguments.is_object() { arguments } else { &empty };
    if !WRITE_TOOLS.contains(&effective_name(name, args).as_str()) {
        return String::new();
    }
    let args = if name.trim() == "ducky_call_tool" && args["arguments"].is_object() { &args["arguments"] } else { args };
    let path = field(args, "relative_path");
    if path.is_empty() { field(args, "path") } else { path }.trim().to_string()
}

/// What a turn wrote, and the writes that failed (`record_write_from_tool`).
#[derive(Default)]
pub struct Writes {
    pub written: BTreeSet<String>,
    pub failures: Vec<String>,
}

impl Writes {
    pub fn record(&mut self, rec: &ToolRecord) {
        let rel = write_path_from_tool(&rec.name, &rec.arguments);
        if rel.is_empty() {
            return;
        }
        if rec.status == "success" || rec.result.get("ok") == Some(&json!(true)) {
            self.written.insert(rel);
        } else {
            self.failures.push(rel);
        }
    }
}

/// `claimed_paths`: the Verse files the reply says were written.
pub fn claimed_paths(text: &str) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut found = Vec::new();
    for caps in PATH.captures_iter(text) {
        let whole = caps.get(0).expect("a match");
        if !is_write_claim(text, whole.start(), whole.end()) {
            continue;
        }
        let raw = caps.get(1).or(caps.get(2)).unwrap_or(whole).as_str().trim();
        let key = normalize_rel(raw);
        if !key.is_empty() && seen.insert(key) {
            found.push(raw.replace('\\', "/"));
        }
    }
    found
}

/// `fake_write_warning`.
pub fn fake_write_warning(message: &Value, writes: &Writes) -> Option<String> {
    if !truthy(message) {
        return None;
    }
    let text = reply_text(message);
    if !WRITE_CLAIM.is_match(&text) {
        return None;
    }
    let written: BTreeSet<String> = writes.written.iter().filter(|p| !p.is_empty()).map(|p| normalize_rel(p)).collect();
    let claimed = claimed_paths(&text);
    let missing: Vec<&String> = claimed.iter().filter(|p| !written.contains(&normalize_rel(p))).collect();
    if (!claimed.is_empty() && missing.is_empty()) || (claimed.is_empty() && !written.is_empty()) {
        return None;
    }
    let wrote = if writes.written.is_empty() { "(nothing)".to_string() } else { writes.written.iter().cloned().collect::<Vec<_>>().join(", ") };
    let detail = if missing.is_empty() {
        "This reply says files were written, but no write tool succeeded. ".to_string()
    } else {
        format!("Listed but not written this turn: {}. ", missing.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", "))
    };
    let failed = writes.failures.join(", ");
    let fail_bit = if failed.is_empty() { String::new() } else { format!("Write tools failed for: {failed}. ") };
    Some(format!("{detail}{fail_bit}This turn actually wrote: {wrote}. Say what broke — do not invent files."))
}

pub fn append_write_claim_warning(message: &Value, warning: &str) -> Value {
    let mut out = with_banner(message, "Files not written", warning);
    out["write_claim_warning"] = json!(warning);
    out
}

// ---- "verified" with no check, and hand-backs ---------------------------------------

static VERIFY_CLAIM: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?is)\b(verified|verification passed|compiles\b|compiled successfully|wired\b|wiring (?:is )?done|build succeeded|tests? pass(?:ed)?|\bPASS\b|errors? (?:are )?fixed|done when is met)\b")
});
static HANDOFF: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?is)(run .{0,40}to check|confirm it compiles|tell me to continue|playtest and|build Verse|drag (?:it )?in Details|restart UEFN|you can verify|once you (?:build|playtest|confirm))")
});
static DESTRUCTIVE: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\b(?:restart|close|delete|remove|overwrite|reset|wipe|discard|revert|kill)\b"));

/// `fake_verify_warning`. `has_evidence`: a check tool returned ok this turn.
pub fn fake_verify_warning(message: &Value, has_evidence: bool) -> Option<&'static str> {
    if !truthy(message) || !VERIFY_CLAIM.is_match(&reply_text(message)) || has_evidence {
        return None;
    }
    Some("This reply claims the work is verified / compiled / wired / PASS, but no check tool returned ok this turn. Run workspace_compile_verse, get_verse_editables, ListClassicDeviceOptions, verse_test_run, validate_uefn_asset, take_high_res_screenshot, or changeset_list first.")
}

fn is_destructive_question(text: &str, start: usize, end: usize) -> bool {
    let marks = ['.', '!', '?', '\n'];
    let s = text[..start].rfind(marks).map_or(0, |at| at + 1);
    let e = text[end..].find(marks).map_or(text.len(), |at| end + at);
    e < text.len() && text[e..].starts_with('?') && DESTRUCTIVE.is_match(&text[s..e])
}

/// `handoff_warning`: silent when the turn asked through ducky_ask_user, or each match is a
/// question about a destructive step.
pub fn handoff_warning(message: &Value, asked_user: bool) -> Option<&'static str> {
    if !truthy(message) || asked_user {
        return None;
    }
    let text = reply_text(message);
    HANDOFF.find_iter(&text).any(|m| !is_destructive_question(&text, m.start(), m.end())).then_some(
        "This reply hands work back to the user (check / compile / continue / playtest / Build Verse / Details / restart). Finish the turn yourself — run the check tool, or call ducky_ask_user only for a real fork.",
    )
}

pub fn append_verify_warning(message: &Value, warning: &str, title: &str) -> Value {
    let mut out = with_banner(message, title, warning);
    let mut warnings = message.get("verify_warnings").and_then(Value::as_array).cloned().unwrap_or_default();
    warnings.push(json!(warning));
    out["verify_warnings"] = Value::Array(warnings);
    out
}

/// What `_run_agent_loop` watches while a turn runs, for the checks on its reply.
#[derive(Default)]
pub struct TurnGuards {
    pub delegation_tools: BTreeSet<String>,
    pub writes: Writes,
    pub asked_user: bool,
    pub tools_run: usize,
}

impl TurnGuards {
    pub fn tool_start(&mut self, rec: &ToolRecord) {
        if matches!(rec.name.as_str(), "ducky_spawn_chat" | "ducky_send_chat_message") {
            self.delegation_tools.insert(rec.name.clone());
        }
        if super::toolsets::effective_tool_name(&rec.name, &rec.arguments) == "ducky_ask_user" {
            self.asked_user = true;
        }
    }

    pub fn tool_end(&mut self, rec: &ToolRecord) {
        self.tools_run += 1;
        self.writes.record(rec);
    }

    /// The reply with its banners, and each warning's text for a `delegation_warning` push,
    /// in Python's order. Each check reads the reply as the earlier banners left it.
    /// `undo_ticks` runs only when files were invented: it reopens the plan steps this turn
    /// ticked and returns the "Not done" line.
    pub fn finish(&self, message: &Value, delegator: bool, has_evidence: bool, undo_ticks: impl FnOnce(&Value) -> Option<String>) -> (Value, Vec<String>) {
        let mut msg = message.clone();
        let mut pushes = Vec::new();
        if let Some(w) = fake_delegation_warning(delegator, &msg, &self.delegation_tools) {
            msg = append_delegation_warning(&msg, w);
            pushes.push(w.to_string());
        }
        if let Some(w) = fake_write_warning(&msg, &self.writes) {
            msg = append_write_claim_warning(&msg, &w);
            pushes.push(w);
            if let Some(undone) = undo_ticks(&msg) {
                msg = append_verify_warning(&msg, &undone, "Not done");
                pushes.push(undone);
            }
        }
        if let Some(w) = fake_verify_warning(&msg, has_evidence) {
            msg = append_verify_warning(&msg, w, "Not verified");
            pushes.push(w.to_string());
        }
        if let Some(w) = handoff_warning(&msg, self.asked_user) {
            msg = append_verify_warning(&msg, w, "Hand-off");
            pushes.push(w.to_string());
        }
        (msg, pushes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delegation_needs_a_swarm_tool() {
        let said = json!({"content": "Handing off to a specialist now."});
        assert!(is_delegator("", Some(&["builtin_ducky".to_string()])));
        assert!(!is_delegator("", Some(&["builtin_ducky".to_string(), "builtin_uefn".to_string()])));
        assert!(fake_delegation_warning(true, &said, &BTreeSet::new()).is_some());
        assert!(fake_delegation_warning(true, &said, &["ducky_spawn_chat".to_string()].into()).is_none());
        assert!(fake_delegation_warning(false, &said, &BTreeSet::new()).is_none());
        assert!(append_delegation_warning(&json!({"content": ""}), "w")["content"].as_str().unwrap().starts_with("⚠ **Delegation"));
    }

    #[test]
    fn claimed_files_must_be_written() {
        let said = json!({"content": "I wrote `Verse/game.verse` and left Verse/other.verse untouched."});
        assert_eq!(claimed_paths(&reply_text(&said)), ["Verse/game.verse"]);
        let mut writes = Writes::default();
        let warning = fake_write_warning(&said, &writes).unwrap();
        assert!(warning.starts_with("Listed but not written this turn: Verse/game.verse. ") && warning.contains("(nothing)"));
        writes.written.insert("Content/Verse/game.verse".into());
        assert!(fake_write_warning(&said, &writes).is_none());
        assert_eq!(write_path_from_tool("ducky_call_tool", &json!({"name": "workspace_edit_file", "arguments": {"path": "a.verse"}})), "a.verse");
    }

    #[test]
    fn verify_and_handoff() {
        assert!(fake_verify_warning(&json!({"content": "It compiles."}), false).is_some());
        assert!(fake_verify_warning(&json!({"content": "It compiles."}), true).is_none());
        assert!(handoff_warning(&json!({"content": "Now build Verse and playtest."}), false).is_some());
        assert!(handoff_warning(&json!({"content": "Should I restart UEFN?"}), false).is_none());
        let twice = append_verify_warning(&append_verify_warning(&json!({"content": "x"}), "a", "Not verified"), "b", "Hand-off");
        assert_eq!(twice["verify_warnings"], json!(["a", "b"]));
    }
}
