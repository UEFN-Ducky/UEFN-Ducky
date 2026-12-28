//! The approval gate for agents' commands and file changes
//! (`backend/tools/panel/permission_prompt.py`): what a card offers, the rules a chat
//! remembers, its approval mode, and "Allow everything" passed down the started-by links.
//!
//! Never answers "allowed" on an error: a card that can't be shown is a deny, a rule
//! that can't be read is no rule (so the card shows), a chat that can't be found passes
//! nothing down.
//!
//! `ducky_permission_prompt` itself (its card on the question broker) is in `panel::ask`.
//! ponytail: the per-agent mode list
//! (`chat_permissions`, `update_agent_plugin`) reads Python plugin registrations and stays
//! there too.
#![allow(dead_code)]

use std::future::Future;
use std::path::Path;
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use serde_json::{json, Value};

use crate::store::pyjson::{dumps, pystr, truthy};
use crate::terminals::approval::{command_key, risk};
use crate::tools::core::{arg_str, REPOS};

const ONCE: &str = "once";
const ALWAYS: &str = "always";
const ALL: &str = "all";
const DENY: &str = "deny";
const QUESTION_ID: &str = "agent_permission";
const ALL_RULE: &str = "*";

const SHELL_TOOLS: [&str; 2] = ["Bash", "PowerShell"];
const FILE_TOOLS: [&str; 4] = ["Write", "Edit", "MultiEdit", "NotebookEdit"];
/// Change nothing, so they never ask.
const READ_ONLY_TOOLS: [&str; 5] = ["Read", "Glob", "Grep", "LS", "NotebookRead"];
/// `write_claim_guard.WRITE_TOOLS`, then the moves and deletes.
const DUCKY_FILE_TOOLS: [&str; 7] = [
    "workspace_write_file",
    "workspace_edit_file",
    "workspace_multi_edit",
    "workspace_replace_lines",
    "create_project_verse_file",
    "workspace_delete_file",
    "workspace_move_file",
];
const DUCKY_EDIT_RULE: &str = "ducky:edits";
pub const SANDBOX_RULE: &str = "sandbox:commands";
const FOLDER_RULE: &str = "folder:";
/// Folders the person always allowed, for every ducky.
const SHARED_FOLDERS_KEY: &str = "agent_allow_folders";
const EVERYWHERE_TITLE: &str = "Settings → Permissions";

pub const MODE_ASK: &str = "ask";
pub const MODE_EDITS: &str = "edits";
pub const MODE_ALL: &str = "all";

/// Where the rows live: one per chat, not on the chat record (the app saves its chat
/// during a turn, which would wipe a rule written mid-turn).
pub const TABLE: &str = "workspace_state";

/// A rule read that failed is retried this long before it counts as no rules.
const READ_RETRY: Duration = Duration::from_millis(200);

static CHAIN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(;|&&|\|\||\||`|\$\(|>|<|\n)").expect("chain pattern"));

/// The `workspace_state` rows, the chats and the person's Settings switch.
pub trait Rows {
    fn get(&self, key: &str) -> Result<Option<Value>, String>;
    fn set(&self, key: &str, value: Value) -> Result<(), String>;
    fn delete(&self, key: &str) -> Result<(), String>;
    /// False when it is gone or can't be read.
    fn chat_exists(&self, conv: &str) -> bool;
    /// The chat's title, '' when unknown.
    fn title(&self, conv: &str) -> String;
    /// The person's own "Allow everything in every chat" switch (no AI can set it).
    fn everywhere(&self) -> bool;
}

/// The approval card: `ducky_ask_user(questions, title)`'s answer, as JSON.
pub type Ask<'a> = &'a dyn Fn(Value, &str) -> Value;

fn cut(text: &str, chars: usize) -> String {
    text.chars().take(chars).collect()
}

/// `str(a.get(x) or a.get(y) or "")`.
fn first_arg(args: &Value, names: &[&str]) -> String {
    names.iter().map(|name| arg_str(args, name)).find(|v| !v.is_empty()).unwrap_or_default()
}

fn is_sep(c: char) -> bool {
    c == '/' || (cfg!(windows) && c == '\\')
}

/// `os.path.dirname`.
fn dirname(path: &str) -> String {
    let drive = if cfg!(windows) && path.as_bytes().get(1) == Some(&b':') { 2 } else { 0 };
    let (d, p) = path.split_at(drive);
    let head = match p.rfind(is_sep) {
        Some(at) => &p[..at + 1],
        None => "",
    };
    let stripped = head.trim_end_matches(is_sep);
    format!("{d}{}", if stripped.is_empty() { head } else { stripped })
}

/// `os.path.normcase`.
fn normcase(path: &str) -> String {
    if cfg!(windows) { path.replace('/', "\\").to_lowercase() } else { path.to_string() }
}

fn is_under(path: &str, root: &str) -> bool {
    use crate::files::paths::{real_path, rel_from_root};
    rel_from_root(&real_path(Path::new(path)), &real_path(Path::new(root))).is_some()
}

/// What the card shows, and the rule key "always allow" would remember ('' = never).
pub fn describe(tool: &str, input: &Value, project_root: &str) -> Value {
    let name = if tool.trim().is_empty() { "tool" } else { tool.trim() };
    if SHELL_TOOLS.contains(&name) {
        let command = arg_str(input, "command").trim().to_string();
        let reason = risk(&command);
        let key = if !reason.is_empty() || CHAIN.is_match(&command) || command.is_empty() { String::new() } else { format!("{name}:{}", command_key(&command)) };
        let desc = arg_str(input, "description").trim().to_string();
        return json!({
            "prompt": format!("Allow the agent to run this command?{}", if desc.is_empty() { String::new() } else { format!(" ({desc})") }),
            "detail": if command.is_empty() { "(empty command)".to_string() } else { command.clone() },
            "warning": reason,
            "risky": !reason.is_empty() || command.is_empty(),
            "rule_label": if key.is_empty() { String::new() } else { command_key(&command) },
            "rule": key,
        });
    }
    if FILE_TOOLS.contains(&name) {
        let path = first_arg(input, &["file_path", "notebook_path"]).trim().to_string();
        let folder = if path.is_empty() { String::new() } else { dirname(&path) };
        let outside = !path.is_empty() && !project_root.is_empty() && !is_under(&path, project_root);
        return json!({
            "prompt": format!("Allow the agent to {} this file?", if name == "Write" { "create" } else { "edit" }),
            "detail": if path.is_empty() { cut(&dumps(input), 2000) } else { path.clone() },
            "warning": if outside { "Outside the project folder." } else { "" },
            "risky": false,
            "rule": if folder.is_empty() { String::new() } else { format!("{name}:{}", folder.to_lowercase()) },
            "rule_label": if folder.is_empty() { String::new() } else { format!("edits in {folder}") },
        });
    }
    let detail = first_arg(input, &["url", "query"]);
    json!({
        "prompt": format!("Allow the agent to use {name}?"),
        "detail": if detail.is_empty() { cut(&dumps(input), 2000) } else { detail },
        "warning": "",
        "risky": false,
        "rule": name,
        "rule_label": name,
    })
}

fn rules_key(conv: &str) -> String {
    format!("agent_allow:{conv}")
}

fn started_key(conv: &str) -> String {
    format!("agent_started_by:{conv}")
}

fn mode_key(conv: &str) -> String {
    format!("agent_mode:{conv}")
}

fn texts(doc: Option<Value>) -> Vec<String> {
    match doc {
        Some(Value::Array(items)) => items.iter().map(pystr).filter(|r| !r.trim().is_empty()).collect(),
        _ => Vec::new(),
    }
}

/// What this chat said to always allow ("*" = everything). A read that failed is retried:
/// counted as "no rules" at once, a team whose chats allowed everything had its commands
/// wait on cards nobody saw (Oct 12 2026).
#[allow(clippy::disallowed_methods)] // a short retry on a store read that blocks anyway
pub fn rules(rows: &dyn Rows, conv: &str) -> Vec<String> {
    if conv.is_empty() {
        return Vec::new();
    }
    for attempt in 0..3 {
        match rows.get(&rules_key(conv)) {
            Ok(doc) => return texts(doc),
            Err(err) if attempt == 2 => eprintln!("could not read the approval rules of chat {conv}: {err}"),
            Err(_) => std::thread::sleep(READ_RETRY),
        }
    }
    Vec::new()
}

/// Save this chat's rules. False when the save failed (logged): the rule is lost.
fn store_rules(rows: &dyn Rows, conv: &str, rules: &[String]) -> bool {
    let saved = if rules.is_empty() { rows.delete(&rules_key(conv)) } else { rows.set(&rules_key(conv), json!(rules)) };
    saved.map_err(|err| eprintln!("could not save the approval rules of chat {conv}: {err}")).is_ok()
}

/// Add `rule` to the chat's rules. False only when saving it failed.
pub fn remember(rows: &dyn Rows, conv: &str, rule: &str) -> bool {
    if conv.is_empty() || rule.is_empty() {
        return true;
    }
    let mut all = rules(rows, conv);
    if all.iter().any(|r| r == rule) {
        return true;
    }
    all.push(rule.to_string());
    let start = all.len().saturating_sub(200);
    store_rules(rows, conv, &all[start..])
}

/// Save who started this chat's run, or clear it (started from its own chat, a schedule,
/// the Workflows screen). "Allow everything" passes down this link only.
pub fn note_started_by(rows: &dyn Rows, conv: &str, starter: &str) {
    let (conv, starter) = (conv.trim(), starter.trim());
    if conv.is_empty() {
        return;
    }
    let _ = if !starter.is_empty() && starter != conv { rows.set(&started_key(conv), json!(starter)) } else { rows.delete(&started_key(conv)) };
}

pub fn started_by(rows: &dyn Rows, conv: &str) -> String {
    if conv.is_empty() {
        return String::new();
    }
    match rows.get(&started_key(conv)) {
        Ok(Some(Value::String(starter))) => starter.trim().to_string(),
        _ => String::new(),
    }
}

/// The chat whose "Allow everything" covers this one: itself, or the chat that started its
/// run (and so on up, a deleted chat ending it); '' when none.
pub fn allow_source(rows: &dyn Rows, conv: &str) -> String {
    let mut seen: Vec<String> = Vec::new();
    let mut cid = conv.trim().to_string();
    while !cid.is_empty() && !seen.contains(&cid) && seen.len() < 8 {
        if !seen.is_empty() && !rows.chat_exists(&cid) {
            return String::new();
        }
        if rules(rows, &cid).iter().any(|r| r == ALL_RULE) {
            return cid;
        }
        let up = started_by(rows, &cid);
        seen.push(cid);
        cid = up;
    }
    String::new()
}

/// "Allow everything" was picked in this chat, in the chat that started its run, or for
/// every chat in Settings.
pub fn allows_everything(rows: &dyn Rows, conv: &str) -> bool {
    rows.everywhere() || !allow_source(rows, conv).is_empty()
}

/// For the chat's context panel: on, set here, or from which chat (or Settings).
pub fn allow_state(rows: &dyn Rows, conv: &str) -> Value {
    let src = allow_source(rows, conv);
    let own = !src.is_empty() && src == conv.trim();
    if !own && rows.everywhere() {
        return json!({"on": true, "own": false, "from_title": EVERYWHERE_TITLE});
    }
    let from_title = if src.is_empty() || own {
        String::new()
    } else {
        Some(rows.title(&src)).filter(|t| !t.is_empty()).unwrap_or_else(|| "the chat that started it".into())
    };
    json!({"on": !src.is_empty(), "own": own, "from_title": from_title})
}

/// The chat at the top of this chat's started-by links, '' when no other chat started it.
/// A card for this chat shows there too (Oct 15 2026: a member's card waited in its own
/// chat, which nobody had open, and the whole team stopped).
pub fn starter_root(rows: &dyn Rows, conv: &str) -> String {
    let mut seen: Vec<String> = Vec::new();
    let mut top = String::new();
    let mut cid = conv.trim().to_string();
    while !cid.is_empty() && !seen.contains(&cid) && seen.len() < 8 {
        seen.push(cid.clone());
        let up = started_by(rows, &cid);
        if up.is_empty() || seen.contains(&up) || !rows.chat_exists(&up) {
            break;
        }
        top = up.clone();
        cid = up;
    }
    top
}

fn own_mode_asks(rows: &dyn Rows, conv: &str) -> bool {
    !conv.is_empty() && matches!(rows.get(&mode_key(conv)), Ok(Some(Value::String(mode))) if mode == MODE_ASK)
}

fn store_own_mode(rows: &dyn Rows, conv: &str, mode: &str) {
    if !conv.is_empty() {
        let _ = if mode == MODE_ASK { rows.set(&mode_key(conv), json!(MODE_ASK)) } else { rows.delete(&mode_key(conv)) };
    }
}

/// This chat's approval mode: "all" while Allow everything covers it, else "ask" or the
/// default "edits".
pub fn permission_mode(rows: &dyn Rows, conv: &str) -> &'static str {
    let conv = conv.trim();
    if allows_everything(rows, conv) {
        MODE_ALL
    } else if own_mode_asks(rows, conv) {
        MODE_ASK
    } else {
        MODE_EDITS
    }
}

/// Turn this chat's own "Allow everything" on or off (its other rules stay).
pub fn set_allow_everything(rows: &dyn Rows, conv: &str, on: bool) {
    let conv = conv.trim();
    if conv.is_empty() {
        return;
    }
    if on {
        remember(rows, conv, ALL_RULE);
        return;
    }
    let all = rules(rows, conv);
    if all.iter().any(|r| r == ALL_RULE) {
        store_rules(rows, conv, &all.into_iter().filter(|r| r != ALL_RULE).collect::<Vec<_>>());
    }
}

/// Pick this chat's mode. Its remembered rules stay; Allow everything goes on or off with it.
pub fn set_permission_mode(rows: &dyn Rows, conv: &str, mode: &str) -> Result<(), String> {
    if ![MODE_ASK, MODE_EDITS, MODE_ALL].contains(&mode) {
        return Err(format!("Unknown permission mode: '{mode}'"));
    }
    let conv = conv.trim();
    if !conv.is_empty() {
        set_allow_everything(rows, conv, mode == MODE_ALL);
        store_own_mode(rows, conv, mode);
    }
    Ok(())
}

/// Claude Code's `--permission-mode` for this chat's next turn.
pub fn claude_permission_mode(rows: &dyn Rows, conv: &str, configured: &str) -> String {
    if permission_mode(rows, conv) == MODE_ASK {
        return "default".into();
    }
    Some(configured.trim()).filter(|c| !c.is_empty()).unwrap_or("acceptEdits").to_string()
}

/// What the embedded Ducky agent does before this tool: "run", "ask" or "refuse".
pub fn ducky_tool_gate(rows: &dyn Rows, conv: &str, tool: &str, destructive: bool) -> &'static str {
    if !destructive && !DUCKY_FILE_TOOLS.contains(&tool) {
        return "run";
    }
    match permission_mode(rows, conv) {
        MODE_ALL => "run",
        MODE_ASK => "ask",
        _ if destructive => "refuse",
        _ => "run",
    }
}

fn ducky_card(tool: &str, args: &Value, agent_label: &str) -> Value {
    let empty = json!({});
    let args = if args.is_object() { args } else { &empty };
    let raw = cut(&dumps(args), 2000);
    if DUCKY_FILE_TOOLS.contains(&tool) {
        let path = first_arg(args, &["relative_path", "path", "source"]).trim().to_string();
        let (verb, detail) = match tool {
            "workspace_move_file" => ("move", format!("{path} → {}", arg_str(args, "destination").trim())),
            "workspace_delete_file" => ("delete", path),
            _ => ("edit", path),
        };
        let rule = if verb == "edit" { DUCKY_EDIT_RULE } else { "" };
        return json!({
            "prompt": format!("Allow {agent_label} to {verb} this file?"),
            "detail": if detail.is_empty() { raw } else { detail },
            "warning": "",
            "risky": false,
            "rule": rule,
            "rule_label": if rule.is_empty() { "" } else { "file edits" },
        });
    }
    json!({
        "prompt": format!("Allow {agent_label} to run {tool}?"),
        "detail": raw,
        "warning": "This change is hard to undo.",
        "risky": true,
        "rule": "",
        "rule_label": "",
    })
}

/// Approval card for one embedded Ducky tool call (skipped when a rule already allows it).
pub fn approve_ducky_tool(rows: &dyn Rows, conv: &str, tool: &str, args: &Value, agent_label: &str, ask: Ask) -> bool {
    let card = ducky_card(tool, args, agent_label);
    let rule = pystr(&card["rule"]);
    if !rule.is_empty() && rules(rows, conv).contains(&rule) {
        return true;
    }
    let (answer, _) = ask_card(&card, if tool.is_empty() { "tool" } else { tool }, ask);
    match answer.as_str() {
        ALL => {
            remember(rows, conv, ALL_RULE);
            true
        }
        ALWAYS if !rule.is_empty() => {
            remember(rows, conv, &rule);
            true
        }
        ONCE => true,
        _ => false,
    }
}

/// A card the person answers every time: no rule and no "Allow everything" stands in for
/// their yes, and the card offers neither. Err: why not, for the agent.
pub fn approve_each_time(says: &str, tool: &str, detail: &str, ask: Ask) -> Result<(), String> {
    let card = json!({"prompt": format!("Allow the agent to {says}?"), "detail": detail, "each_time": true});
    let (answer, note) = ask_card(&card, says, ask);
    match answer.as_str() {
        ONCE => Ok(()),
        DENY if note.is_empty() => Err(format!("The person said no to {tool}: nothing was sent or changed. Don't call it again; ask them what to do instead.")),
        DENY => Err(format!("The person said no to {tool}, nothing was sent or changed. They wrote: {note}")),
        other => Err(format!("{tool} did not run, nothing was sent or changed. No approval: {other}")),
    }
}

fn shared_folders(rows: &dyn Rows) -> Vec<String> {
    texts(rows.get(SHARED_FOLDERS_KEY).ok().flatten())
}

/// Allow `folder` for every ducky. False when it could not be saved.
fn share_folder(rows: &dyn Rows, folder: &str) -> bool {
    let mut folders = shared_folders(rows);
    if folders.iter().any(|f| f == folder) {
        return true;
    }
    folders.push(folder.to_string());
    let start = folders.len().saturating_sub(200);
    rows.set(SHARED_FOLDERS_KEY, json!(&folders[start..])).is_ok()
}

/// Folders outside the person's projects that were always allowed: for every ducky, and
/// the ones this chat allowed before they were shared.
pub fn approved_folders(rows: &dyn Rows, conv: &str) -> Vec<String> {
    let mut out = shared_folders(rows);
    for own in rules(rows, conv).iter().filter_map(|r| r.strip_prefix(FOLDER_RULE)) {
        if !out.iter().any(|f| f == own) {
            out.push(own.to_string());
        }
    }
    out
}

/// Card for an agent reaching `path` in `folder`, outside the person's Ducky projects:
/// '' when it may go ahead, else why not, for the agent.
pub fn approve_outside_folder(rows: &dyn Rows, conv: &str, folder: &str, path: &str, agent_label: &str, ask: Ask) -> String {
    if allows_everything(rows, conv) || approved_folders(rows, conv).iter().any(|f| f == folder) {
        return String::new();
    }
    let rule = format!("{FOLDER_RULE}{folder}");
    let card = json!({
        "prompt": format!("Allow {agent_label} to use files in this folder? It is outside your Ducky projects."),
        "detail": if normcase(path) == normcase(folder) { folder.to_string() } else { format!("{folder}\n(for {path})") },
        "warning": "",
        "risky": false,
        "rule": rule,
        "rule_label": "this folder",
        "always_label": "Always allow this folder",
        "always_description": "Every ducky may use it. Don't ask again.",
    });
    let (answer, note) = ask_card(&card, "Folder outside your projects", ask);
    match answer.as_str() {
        ALL => {
            remember(rows, conv, ALL_RULE);
        }
        ALWAYS if !share_folder(rows, folder) => {
            remember(rows, conv, &rule);
        }
        _ => {}
    }
    match answer.as_str() {
        ALL | ALWAYS | ONCE => String::new(),
        DENY => {
            let said = if note.is_empty() { String::new() } else { format!(" and said: {note}") };
            format!("The person said no to {folder}{said}. Don't retry it; ask them what to do instead.")
        }
        other => format!("Couldn't ask the person about {folder} ({other}). Tell them it is outside their Ducky projects."),
    }
}

/// "Allow once" lends the folder this long: the read and the write the agent asked for.
pub const ASKED_LEND_S: f64 = 120.0;
const IS_DIGEST: &str = "That is a UEFN Verse digest (Epic's API listing). Read it with search_verse_digest(query) or get_verse_api(name); \
                         list_verse_digests lists every digest. File tools never open AppData.";
const NEVER_LENT: &str = "Ducky never opens system, app-data, hidden or whole-user folders. Ask the person to put the file in one of their \
                          projects or a normal folder, such as one in Documents.";
const NO_CHAT: &str = "Tell the person their folder is outside their Ducky projects.";

/// `_nearest_folder`: `path` when it is a folder, else its closest existing parent: a new
/// file in a new subfolder asks for the folder that is already there.
#[allow(clippy::disallowed_methods)] // blocking, as every card is
fn nearest_folder(path: &str) -> String {
    let mut at = Path::new(path);
    while !at.is_dir() {
        match at.parent() {
            Some(parent) if parent != at && !parent.as_os_str().is_empty() => at = parent,
            _ => break,
        }
    }
    at.to_string_lossy().into_owned()
}

/// `_is_verse_digest`: a file in a `Digests` folder, or named `*.digest.verse`.
fn is_verse_digest(path: &str) -> bool {
    let parts: Vec<String> = Path::new(path).components().map(|part| part.as_os_str().to_string_lossy().to_lowercase()).collect();
    parts.iter().any(|part| part == "digests") || parts.last().is_some_and(|name| name.ends_with(".digest.verse"))
}

/// `run_folders.ask_to_lend`: an agent's file tool named `path`, outside the person's Ducky
/// projects: ask the person whether its chat may use that folder. '' when it may now (the
/// folder is lent in `data_dir` for [`ASKED_LEND_S`]), else why not, for the agent. Blocking:
/// it waits for the card.
pub fn ask_to_lend(rows: &dyn Rows, data_dir: &Path, conv: &str, path: &str, agent_label: &str, ask: Ask) -> String {
    use crate::agent_host::run_folders;
    if is_verse_digest(path) {
        // Oct 30 2026: an agent retried workspace_read_file on Fortnite.digest.verse in UEFN's
        // AppData four times; the digest tools read exactly those files.
        return IS_DIGEST.into();
    }
    let conv = conv.trim();
    if conv.is_empty() {
        return NO_CHAT.into();
    }
    let folder = run_folders::usable_folder(&json!(nearest_folder(path)));
    lend_folder(rows, data_dir, conv, &folder, path, agent_label, ask)
}

/// The card for `folder` ('' = one Ducky never lends), and the loan when the person allows it.
fn lend_folder(rows: &dyn Rows, data_dir: &Path, conv: &str, folder: &str, path: &str, agent_label: &str, ask: Ask) -> String {
    if folder.is_empty() {
        return NEVER_LENT.into();
    }
    let refusal = approve_outside_folder(rows, conv, folder, path, agent_label, ask);
    if refusal.is_empty() {
        if let Err(failed) = crate::agent_host::run_folders::grant(data_dir, conv, &[folder.to_string()], ASKED_LEND_S) {
            return format!("The person allowed {folder}, but Ducky could not note it ({failed}). Try once more.");
        }
    }
    refusal
}

/// This chat runs sandbox commands without a card.
pub fn allows_sandbox(rows: &dyn Rows, conv: &str) -> bool {
    let conv = conv.trim();
    !conv.is_empty() && (allows_everything(rows, conv) || rules(rows, conv).iter().any(|r| r == SANDBOX_RULE))
}

pub fn allow_sandbox(rows: &dyn Rows, conv: &str) {
    if !conv.trim().is_empty() {
        remember(rows, conv.trim(), SANDBOX_RULE);
    }
}

/// How a remembered rule reads in the permissions pop-up ("Bash: git status").
pub fn shown_rule(rule: &str) -> String {
    match rule {
        DUCKY_EDIT_RULE => "Ducky: file edits".into(),
        SANDBOX_RULE => "Sandbox: commands".into(),
        _ => match rule.split_once(':') {
            Some((tool, rest)) if !rest.is_empty() => format!("{tool}: {rest}"),
            _ => rule.into(),
        },
    }
}

/// What this chat may do without asking, apart from Allow everything (that is the mode).
pub fn allowed_rules(rows: &dyn Rows, conv: &str) -> Value {
    let mut all: Vec<String> = rules(rows, conv).into_iter().filter(|r| r != ALL_RULE).collect();
    for folder in shared_folders(rows) {
        let rule = format!("{FOLDER_RULE}{folder}");
        if !all.contains(&rule) {
            all.push(rule);
        }
    }
    all.iter().map(|r| json!({"rule": r, "label": shown_rule(r)})).collect()
}

pub fn forget_rule(rows: &dyn Rows, conv: &str, rule: &str) {
    let all = rules(rows, conv);
    if all.iter().any(|r| r == rule) {
        store_rules(rows, conv, &all.into_iter().filter(|r| r != rule).collect::<Vec<_>>());
    }
    if let Some(folder) = rule.strip_prefix(FOLDER_RULE) {
        let shared = shared_folders(rows);
        if shared.iter().any(|f| f == folder) {
            let _ = rows.set(SHARED_FOLDERS_KEY, json!(shared.into_iter().filter(|f| f != folder).collect::<Vec<_>>()));
        }
    }
}

/// Drop every remembered rule; the chat's mode (Allow everything too) stays.
pub fn clear_rules(rows: &dyn Rows, conv: &str) {
    let all = rules(rows, conv);
    let kept: Vec<String> = all.iter().filter(|r| *r == ALL_RULE).cloned().collect();
    if kept != all {
        store_rules(rows, conv, &kept);
    }
}

/// A deleted chat: drop its remembered approvals, who-started-it and mode rows.
pub fn forget_chat(rows: &dyn Rows, conv: &str) {
    if !conv.is_empty() {
        for key in [rules_key(conv), started_key(conv), mode_key(conv)] {
            let _ = rows.delete(&key);
        }
    }
}

/// What to carry to a recycled chat's twin (read it before the old chat is deleted).
pub fn approvals_of(rows: &dyn Rows, conv: &str) -> Value {
    json!({"rules": rules(rows, conv), "started_by": started_by(rows, conv), "mode": if own_mode_asks(rows, conv) { MODE_ASK } else { "" }})
}

pub fn restore_approvals(rows: &dyn Rows, conv: &str, saved: &Value) {
    for rule in saved["rules"].as_array().into_iter().flatten() {
        remember(rows, conv, &pystr(rule));
    }
    note_started_by(rows, conv, &arg_str(saved, "started_by"));
    if saved["mode"] == MODE_ASK {
        store_own_mode(rows, conv, MODE_ASK);
    }
}

/// Show the card: (once / always / all / deny, or why it could not be asked; the note).
fn ask_card(card: &Value, tool: &str, ask: Ask) -> (String, String) {
    let mut options = vec![json!({"id": ONCE, "label": "Allow once", "description": "Run it this time. Ask again next time."})];
    if truthy(&card["rule"]) {
        let label = Some(arg_str(card, "always_label")).filter(|l| !l.is_empty()).unwrap_or_else(|| format!("Always allow {} in this chat", pystr(&card["rule_label"])));
        let description = Some(arg_str(card, "always_description")).filter(|d| !d.is_empty()).unwrap_or_else(|| "Don't ask again for this in this chat.".into());
        options.push(json!({"id": ALWAYS, "label": label, "description": description}));
    }
    // A card that comes every time offers nothing that would stop it.
    if !truthy(&card["each_time"]) {
        options.push(json!({
            "id": ALL,
            "label": "Allow everything in this chat",
            "description": "Never ask again in this chat or the agents it starts: pushes, deletes and publishes run too. Turn it off with the chat's permissions button.",
        }));
    }
    options.push(json!({"id": DENY, "label": "Deny", "description": "Don't run it. The agent is told you said no."}));
    let mut question = json!({"id": QUESTION_ID, "prompt": card["prompt"], "detail": arg_str(card, "detail"), "options": options, "allow_free_text": true});
    if truthy(&card["warning"]) {
        question["warning"] = card["warning"].clone();
    }
    let out = ask(json!([question]), &format!("Approval needed: {tool}"));
    if !out.is_object() {
        return ("Could not show the approval card.".into(), String::new());
    }
    if truthy(&out["error"]) {
        return (pystr(&out["error"]), String::new());
    }
    let row = &out["answers"][QUESTION_ID];
    let selected: Vec<String> = row["selected"].as_array().into_iter().flatten().map(pystr).collect();
    let note = arg_str(row, "text").trim().to_string();
    for choice in [DENY, ALL, ALWAYS, ONCE] {
        if selected.iter().any(|s| s == choice) {
            return (choice.into(), note);
        }
    }
    // Skipped, or typed a reply instead of picking: that is a "no" (with the reason, if any).
    (DENY.into(), note)
}

/// Claude Code's permission result for one tool call (asks the person unless remembered).
pub fn decide(rows: &dyn Rows, tool: &str, input: &Value, conv: &str, project_root: &str, ask: Ask) -> Value {
    let input = if input.is_object() { input.clone() } else { json!({}) };
    let allow = || json!({"behavior": "allow", "updatedInput": input});
    if READ_ONLY_TOOLS.contains(&tool.trim()) {
        return allow();
    }
    let card = describe(tool, &input, project_root);
    let rule = pystr(&card["rule"]);
    if allows_everything(rows, conv) || (!truthy(&card["risky"]) && !rule.is_empty() && rules(rows, conv).contains(&rule)) {
        return allow();
    }
    let (answer, note) = ask_card(&card, if tool.is_empty() { "tool" } else { tool }, ask);
    match answer.as_str() {
        ALL | ALWAYS => {
            let mut out = allow();
            if !remember(rows, conv, if answer == ALL { ALL_RULE } else { &rule }) {
                out["saved"] = json!(false); // the rule did not stick: the same card comes back next time
            }
            out
        }
        ONCE => allow(),
        DENY if note.is_empty() => json!({"behavior": "deny", "message": "The user denied this in the approval card. Don't retry it; ask what to do instead."}),
        DENY => json!({"behavior": "deny", "message": format!("The user denied this and said: {note}")}),
        other => json!({"behavior": "deny", "message": format!("No approval: {other}")}),
    }
}

/// The real rows: ducky.db's `workspace_state`, its chats and the person's Settings.
/// Every call blocks on the store: prefer `spawn_blocking`, so an async worker is not held.
pub struct Kv {
    everywhere: bool,
}

impl Kv {
    pub async fn open() -> Kv {
        let fields = match REPOS.settings().await {
            Ok(settings) => settings.load_fields().await.ok(),
            Err(_) => None,
        };
        Kv { everywhere: fields.is_some_and(|f| f.get("allow_everything_all_chats").is_some_and(truthy)) }
    }
}

/// Runs store work to its end from any thread: a runtime worker, a `block_on` caller, a
/// `spawn_blocking` thread, or a thread with no runtime at all. `Handle::block_on` panics
/// on a thread that is driving a runtime, so the wait happens on a helper thread.
/// ponytail: one short-lived thread per row call; the store does its own work off the
/// runtime (`spawn_blocking`, the writer thread), so a current-thread runtime is fine too.
fn block<T: Send>(work: impl Future<Output = crate::store::Result<T>> + Send) -> Result<T, String> {
    static OWN: LazyLock<tokio::runtime::Runtime> =
        LazyLock::new(|| tokio::runtime::Builder::new_current_thread().enable_all().build().expect("a runtime for the approval rows"));
    let done = match tokio::runtime::Handle::try_current() {
        Ok(handle) => std::thread::scope(|scope| scope.spawn(|| handle.block_on(work)).join()).map_err(|_| "the store call stopped".to_string())?,
        Err(_) => OWN.block_on(work),
    };
    done.map_err(|failed| failed.0)
}

impl Rows for Kv {
    fn get(&self, key: &str) -> Result<Option<Value>, String> {
        block(async { crate::store::kv::get_doc(REPOS.store().await?, TABLE, key.to_string()).await })
    }
    fn set(&self, key: &str, value: Value) -> Result<(), String> {
        block(async { crate::store::kv::set_doc(REPOS.store().await?, TABLE, key.to_string(), value).await })
    }
    fn delete(&self, key: &str) -> Result<(), String> {
        block(async { crate::store::kv::delete_doc(REPOS.store().await?, TABLE, key.to_string()).await })
    }
    fn chat_exists(&self, conv: &str) -> bool {
        matches!(block(async { REPOS.chats().await?.conv_account(conv.to_string()).await }), Ok(Some(_)))
    }
    fn title(&self, conv: &str) -> String {
        let doc = block(async {
            let who = REPOS.who().await?;
            REPOS.chats().await?.conv_get(who, conv.to_string(), None, false).await
        });
        doc.ok().flatten().map(|doc| arg_str(&doc, "title")).unwrap_or_default()
    }
    fn everywhere(&self) -> bool {
        self.everywhere
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::collections::{HashMap, HashSet};

    use super::*;

    #[derive(Default)]
    struct Mem {
        docs: RefCell<HashMap<String, Value>>,
        gone: RefCell<HashSet<String>>,
        everywhere: Cell<bool>,
        failing_reads: Cell<u32>,
        writes_fail: Cell<bool>,
    }

    impl Rows for Mem {
        fn get(&self, key: &str) -> Result<Option<Value>, String> {
            if self.failing_reads.get() > 0 {
                self.failing_reads.set(self.failing_reads.get() - 1);
                return Err("database is locked".into());
            }
            Ok(self.docs.borrow().get(key).cloned())
        }
        fn set(&self, key: &str, value: Value) -> Result<(), String> {
            if self.writes_fail.get() {
                return Err("database is locked".into());
            }
            self.docs.borrow_mut().insert(key.into(), value);
            Ok(())
        }
        fn delete(&self, key: &str) -> Result<(), String> {
            self.docs.borrow_mut().remove(key);
            Ok(())
        }
        fn chat_exists(&self, conv: &str) -> bool {
            !self.gone.borrow().contains(conv)
        }
        fn title(&self, _conv: &str) -> String {
            String::new()
        }
        fn everywhere(&self) -> bool {
            self.everywhere.get()
        }
    }

    /// A card answered with `selected` / `text`; every question it was shown is kept.
    struct Card {
        asked: RefCell<Vec<Value>>,
        answer: Value,
    }

    impl Card {
        fn picks(selected: &[&str], text: &str) -> Card {
            Card { asked: RefCell::default(), answer: json!({"ok": true, "answers": {"agent_permission": {"selected": selected, "text": text, "skipped": false}}}) }
        }
        fn ask(&self) -> impl Fn(Value, &str) -> Value + '_ {
            |questions, _title| {
                self.asked.borrow_mut().push(questions[0].clone());
                self.answer.clone()
            }
        }
        fn ids(&self, at: usize) -> Vec<String> {
            self.asked.borrow()[at]["options"].as_array().unwrap().iter().map(|o| pystr(&o["id"])).collect()
        }
        fn count(&self) -> usize {
            self.asked.borrow().len()
        }
    }

    fn bash(command: &str) -> Value {
        json!({"command": command})
    }

    /// What the real rows hand `block`: store work that finishes off the runtime.
    fn block_answers() {
        let read = async { tokio::task::spawn_blocking(|| 7).await.map_err(|e| crate::store::Error(e.to_string())) };
        assert_eq!(block(read), Ok(7));
        assert_eq!(block(async { Err::<u32, _>(crate::store::Error("database is locked".into())) }), Err("database is locked".to_string()));
    }

    #[tokio::test]
    async fn the_rows_block_on_a_current_thread_runtime() {
        block_answers();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_rows_block_on_a_runtime_worker_and_a_blocking_thread() {
        block_answers();
        tokio::spawn(async { block_answers() }).await.unwrap();
        tokio::task::spawn_blocking(block_answers).await.unwrap();
    }

    #[test]
    fn the_rows_block_on_a_plain_thread() {
        std::thread::spawn(block_answers).join().unwrap();
    }

    fn behavior(out: Value) -> String {
        pystr(&out["behavior"])
    }

    #[test]
    fn a_plain_command_can_be_always_allowed() {
        let (rows, card) = (Mem::default(), Card::picks(&["always"], ""));
        assert_eq!(decide(&rows, "Bash", &bash("git status"), "c1", "", &card.ask()), json!({"behavior": "allow", "updatedInput": {"command": "git status"}}));
        assert_eq!(card.asked.borrow()[0]["detail"], "git status");
        assert_eq!(card.ids(0), ["once", "always", "all", "deny"]);
        assert_eq!(rules(&rows, "c1"), ["Bash:git status"]);
        assert_eq!(behavior(decide(&rows, "Bash", &bash("git status --short"), "c1", "", &card.ask())), "allow");
        assert_eq!(card.count(), 1, "remembered: no second card");
    }

    #[test]
    fn risky_and_chained_commands_never_offer_always() {
        for command in [
            "git push origin main",
            "git push --force",
            "git reset --hard HEAD~1",
            "gh pr create --fill",
            "rm -rf build",
            "py build/build_exes.py",
            "py scripts/release.py --publish",
            "cd repo && git push",
            "git -C C:/repo push origin main",
            "git -C \"C:/My Repo\" push",
            "git -c core.autocrlf=false reset --hard",
            "git --no-pager -C repo clean -fd",
            "gh auth status 2>&1 | head -5",
            "git add -A && git commit -m x",
            "py -3 -c \"\nimport json\nprint(json.dumps({}))\n\"",
        ] {
            let (rows, card) = (Mem::default(), Card::picks(&["once"], ""));
            assert_eq!(behavior(decide(&rows, "Bash", &bash(command), "c1", "", &card.ask())), "allow", "{command}");
            assert_eq!(card.ids(0), ["once", "all", "deny"], "{command}");
            assert!(rules(&rows, "c1").is_empty(), "{command}");
        }
    }

    #[test]
    fn allow_everything_never_asks_again() {
        let (rows, card) = (Mem::default(), Card::picks(&["all"], ""));
        let script = "py -3 -c \"\nimport json\nprint(1)\n\"";
        assert_eq!(behavior(decide(&rows, "Bash", &bash(script), "c1", "", &card.ask())), "allow");
        assert_eq!(rules(&rows, "c1"), ["*"]);
        for (tool, input) in [
            ("Bash", bash("npm run test && npm run lint")),
            ("PowerShell", bash("Get-ChildItem | Select-Object -First 5")),
            ("Write", json!({"file_path": "D:\\elsewhere\\a.txt", "content": "x"})),
            ("WebFetch", json!({"url": "https://example.com"})),
            ("Bash", bash("git push origin main")),
            ("Bash", bash("rm -rf build")),
            ("Bash", bash("git reset --hard HEAD~1")),
        ] {
            assert_eq!(behavior(decide(&rows, tool, &input, "c1", "", &card.ask())), "allow");
        }
        assert_eq!(card.count(), 1);
    }

    #[test]
    fn a_remembered_command_rule_never_covers_a_risky_command() {
        let (rows, card) = (Mem::default(), Card::picks(&["deny"], ""));
        remember(&rows, "c1", "Bash:git push");
        assert_eq!(behavior(decide(&rows, "Bash", &bash("git push"), "c1", "", &card.ask())), "deny");
        assert_eq!(card.count(), 1, "only Allow everything stops the card for a push");
    }

    #[test]
    fn allow_everything_covers_the_runs_a_chat_starts() {
        let (rows, card) = (Mem::default(), Card::picks(&["deny"], ""));
        rows.gone.borrow_mut().insert("deleted".into());
        remember(&rows, "lead", "*");
        note_started_by(&rows, "sub", "lead");
        note_started_by(&rows, "member", "sub");
        note_started_by(&rows, "loop-a", "loop-b");
        note_started_by(&rows, "loop-b", "loop-a");
        remember(&rows, "deleted", "*");
        note_started_by(&rows, "orphan", "deleted");
        for on in ["lead", "sub", "member"] {
            assert!(allows_everything(&rows, on), "{on}");
        }
        for off in ["loop-a", "orphan", "stranger", ""] {
            assert!(!allows_everything(&rows, off), "{off}");
        }
        assert_eq!(behavior(decide(&rows, "Bash", &bash("npm test && git push"), "member", "", &card.ask())), "allow");
        assert_eq!(card.count(), 0);
        assert_eq!(allow_state(&rows, "member"), json!({"on": true, "own": false, "from_title": "the chat that started it"}));
        note_started_by(&rows, "sub", "");
        assert!(!allows_everything(&rows, "sub") && !allows_everything(&rows, "member"));
    }

    #[test]
    fn allow_everything_turns_off_and_goes_with_its_chat() {
        let rows = Mem::default();
        remember(&rows, "c1", "Bash:git status");
        set_allow_everything(&rows, "c1", true);
        assert_eq!(allow_state(&rows, "c1"), json!({"on": true, "own": true, "from_title": ""}));
        set_allow_everything(&rows, "c1", false);
        assert_eq!(rules(&rows, "c1"), ["Bash:git status"]);
        assert!(!allows_everything(&rows, "c1"));
        set_allow_everything(&rows, "c1", true);
        note_started_by(&rows, "c1", "lead");
        let kept = approvals_of(&rows, "c1");
        forget_chat(&rows, "c1");
        assert!(rules(&rows, "c1").is_empty() && started_by(&rows, "c1").is_empty());
        restore_approvals(&rows, "twin", &kept);
        assert!(allows_everything(&rows, "twin"));
        assert_eq!(started_by(&rows, "twin"), "lead");
    }

    #[test]
    fn allow_everything_in_every_chat_never_shows_a_card() {
        let (rows, card) = (Mem::default(), Card::picks(&["deny"], ""));
        assert!(!allows_everything(&rows, "race"));
        assert_eq!(permission_mode(&rows, "race"), MODE_EDITS);
        rows.everywhere.set(true);
        assert!(allows_everything(&rows, "race") && allows_sandbox(&rows, "race"));
        assert_eq!(permission_mode(&rows, "race"), MODE_ALL);
        assert_eq!(behavior(decide(&rows, "Bash", &bash("git push --force"), "race", "", &card.ask())), "allow");
        assert_eq!(card.count(), 0);
        assert_eq!(allow_state(&rows, "race"), json!({"on": true, "own": false, "from_title": "Settings → Permissions"}));
        set_allow_everything(&rows, "own", true);
        assert_eq!(allow_state(&rows, "own")["own"], true);
    }

    #[test]
    fn read_only_tools_never_ask() {
        let (rows, card) = (Mem::default(), Card::picks(&["deny"], ""));
        let input = json!({"file_path": "C:\\data\\a.png"});
        for tool in ["Read", "Glob", "Grep", "LS"] {
            assert_eq!(decide(&rows, tool, &input, "c1", "", &card.ask()), json!({"behavior": "allow", "updatedInput": input}));
        }
        assert_eq!(card.count(), 0);
    }

    #[test]
    fn a_deny_passes_the_reason_and_a_card_that_fails_denies() {
        let rows = Mem::default();
        let card = Card::picks(&[], "use the staging branch");
        assert_eq!(decide(&rows, "Bash", &bash("npm test"), "c1", "", &card.ask()), json!({"behavior": "deny", "message": "The user denied this and said: use the staging branch"}));
        let card = Card::picks(&["deny"], "");
        assert_eq!(decide(&rows, "Bash", &bash("npm test"), "c1", "", &card.ask())["message"], "The user denied this in the approval card. Don't retry it; ask what to do instead.");
        let unreachable = |_: Value, _: &str| json!({"error": "panel not running"});
        assert_eq!(decide(&rows, "Bash", &bash("ls"), "c1", "", &unreachable), json!({"behavior": "deny", "message": "No approval: panel not running"}));
        let garbled = |_: Value, _: &str| json!("not json");
        assert_eq!(decide(&rows, "Bash", &bash("ls"), "c1", "", &garbled), json!({"behavior": "deny", "message": "No approval: Could not show the approval card."}));
        assert!(rules(&rows, "c1").is_empty());
    }

    #[test]
    fn a_push_card_carries_its_warning() {
        let (rows, card) = (Mem::default(), Card::picks(&["once"], ""));
        assert_eq!(behavior(decide(&rows, "Bash", &bash("git push"), "c1", "C:\\GitHub\\plugin", &card.ask())), "allow");
        assert_eq!(card.asked.borrow()[0]["warning"], "Pushes commits to a remote.");
        assert_eq!(card.ids(0), ["once", "all", "deny"]);
    }

    #[test]
    fn a_file_card_shows_its_path() {
        let (rows, card) = (Mem::default(), Card::picks(&["once"], ""));
        let input = json!({"file_path": "D:\\elsewhere\\a.txt", "content": "x"});
        assert_eq!(behavior(decide(&rows, "Write", &input, "c1", "C:\\repo", &card.ask())), "allow");
        assert_eq!(card.asked.borrow()[0]["detail"], "D:\\elsewhere\\a.txt");
        assert_eq!(card.asked.borrow()[0]["warning"], "Outside the project folder.");
        let web = describe("WebFetch", &json!({"url": "https://example.com"}), "");
        assert_eq!((web["rule"].clone(), web["detail"].clone()), (json!("WebFetch"), json!("https://example.com")));
        assert_eq!(describe("Bash", &json!({}), "")["detail"], "(empty command)");
        assert_eq!(describe("Bash", &json!({}), "")["risky"], true);
    }

    #[test]
    fn dirname_matches_python() {
        assert_eq!(dirname("a/b/c.txt"), "a/b");
        assert_eq!(dirname("c.txt"), "");
        assert_eq!(dirname("/c.txt"), "/");
        assert_eq!(dirname("a//c.txt"), "a");
        if cfg!(windows) {
            assert_eq!(dirname("C:\\a.txt"), "C:\\");
            assert_eq!(dirname("D:\\x\\y\\a.txt"), "D:\\x\\y");
        }
    }

    #[test]
    fn a_folder_always_allowed_once_is_allowed_for_every_ducky() {
        let (rows, card) = (Mem::default(), Card::picks(&["always"], ""));
        assert_eq!(approve_outside_folder(&rows, "c1", "D:\\Work\\Repo", "D:\\Work\\Repo\\a.py", "Ducky", &card.ask()), "");
        assert_eq!(card.asked.borrow()[0]["options"][1]["label"], "Always allow this folder");
        assert_eq!(approve_outside_folder(&rows, "c2", "D:\\Work\\Repo", "D:\\Work\\Repo\\b.py", "Ducky", &card.ask()), "");
        assert_eq!(card.count(), 1);
        assert!(approved_folders(&rows, "c2").contains(&"D:\\Work\\Repo".to_string()));
        assert!(allowed_rules(&rows, "c2").as_array().unwrap().contains(&json!({"rule": "folder:D:\\Work\\Repo", "label": "folder: D:\\Work\\Repo"})));
        forget_rule(&rows, "c2", "folder:D:\\Work\\Repo");
        assert!(approved_folders(&rows, "c1").is_empty());
        let no = Card::picks(&["deny"], "not that one");
        assert_eq!(approve_outside_folder(&rows, "c1", "E:\\x", "E:\\x", "Codex", &no.ask()), "The person said no to E:\\x and said: not that one. Don't retry it; ask them what to do instead.");
        let down = |_: Value, _: &str| json!({"error": "panel not running"});
        assert_eq!(approve_outside_folder(&rows, "c1", "E:\\x", "E:\\x", "Codex", &down), "Couldn't ask the person about E:\\x (panel not running). Tell them it is outside their Ducky projects.");
    }

    const LENT: &str = "D:\\Work\\Repo";
    const LENT_FILE: &str = "D:\\Work\\Repo\\sub\\a.py";

    #[test]
    fn a_file_outside_the_projects_asks_once_and_lends_its_folder() {
        use crate::agent_host::run_folders::granted;
        let data = std::env::temp_dir().join(format!("ducky-lend-{}", crate::api::uuid4()));
        let lend = |rows: &Mem, card: &Card, conv: &str| lend_folder(rows, &data, conv, LENT, LENT_FILE, "the agent", &card.ask());
        // "Allow once": one card, and the folder is lent to this chat only.
        let (rows, card) = (Mem::default(), Card::picks(&["once"], ""));
        assert_eq!(lend(&rows, &card, "lend-once"), "");
        assert_eq!((card.count(), granted(&data, "lend-once", &[])), (1, vec![LENT.to_string()]));
        assert!(granted(&data, "lend-other", &[]).is_empty() && approved_folders(&rows, "lend-once").is_empty());
        assert_eq!(card.asked.borrow()[0]["prompt"], "Allow the agent to use files in this folder? It is outside your Ducky projects.");
        // "Allow everything": lent with no card at all.
        let (rows, card) = (Mem::default(), Card::picks(&["deny"], ""));
        set_allow_everything(&rows, "lend-all", true);
        assert_eq!(lend(&rows, &card, "lend-all"), "");
        assert_eq!((card.count(), granted(&data, "lend-all", &[])), (0, vec![LENT.to_string()]));
        // "Always allow this folder": no card the next time, for any ducky.
        let (rows, card) = (Mem::default(), Card::picks(&["always"], ""));
        assert_eq!((lend(&rows, &card, "lend-a"), lend(&rows, &card, "lend-b")), (String::new(), String::new()));
        assert_eq!((card.count(), approved_folders(&rows, "lend-b")), (1, vec![LENT.to_string()]));
        // No: the person's words go to the agent, and nothing is lent.
        let (rows, card) = (Mem::default(), Card::picks(&["deny"], "use the copy in Documents"));
        assert_eq!(lend(&rows, &card, "lend-no"), format!("The person said no to {LENT} and said: use the copy in Documents. Don't retry it; ask them what to do instead."));
        assert!(granted(&data, "lend-no", &[]).is_empty());
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn a_system_folder_a_digest_or_no_chat_never_shows_a_card() {
        let data = std::env::temp_dir().join(format!("ducky-lend-{}", crate::api::uuid4()));
        let (rows, card) = (Mem::default(), Card::picks(&["all"], ""));
        let ask = |path: &str, conv: &str| ask_to_lend(&rows, &data, conv, path, "the agent", &card.ask());
        // A system folder, and the app-data folder.
        let system = if cfg!(windows) { std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".into()) + "\\win.ini" } else { "/".to_string() };
        assert_eq!(ask(&system, "lend-never"), NEVER_LENT);
        if let Some(app_data) = std::env::var("LOCALAPPDATA").ok().filter(|dir| Path::new(dir).is_dir()) {
            assert_eq!(ask(&Path::new(&app_data).join("x.txt").to_string_lossy(), "lend-never"), NEVER_LENT);
        }
        // A folder Ducky never lends gets no card whatever the chat allows.
        assert_eq!(lend_folder(&rows, &data, "lend-never", "", LENT_FILE, "the agent", &card.ask()), NEVER_LENT);
        let digest = if cfg!(windows) { "C:\\Users\\a\\AppData\\Local\\UnrealEditorFortnite\\Saved\\VerseProject\\X\\Digests\\BuiltIn\\Fortnite.digest.verse" } else { "/x/Digests/Fortnite.digest.verse" };
        assert!(ask(digest, "lend-never").starts_with("That is a UEFN Verse digest") && is_verse_digest("Verse.digest.verse") && !is_verse_digest(LENT_FILE));
        assert_eq!(ask(LENT_FILE, " "), NO_CHAT);
        assert_eq!(card.count(), 0);
        assert!(crate::agent_host::run_folders::granted(&data, "lend-never", &[]).is_empty() && !allows_everything(&rows, "lend-never"));
        // The nearest folder that exists is the one asked for: a new file in a new subfolder.
        let here = std::env::temp_dir();
        assert_eq!(Path::new(&nearest_folder(&here.join("no-such-folder-of-ducky").join("new.txt").to_string_lossy())), here.as_path());
    }

    #[test]
    fn a_chat_keeps_its_approval_mode() {
        let rows = Mem::default();
        assert_eq!(permission_mode(&rows, "c1"), "edits");
        remember(&rows, "c1", "Bash:git status");
        set_permission_mode(&rows, "c1", "ask").unwrap();
        assert_eq!(permission_mode(&rows, "c1"), "ask");
        assert!(!allows_everything(&rows, "c1"));
        set_permission_mode(&rows, "c1", "all").unwrap();
        assert_eq!(permission_mode(&rows, "c1"), "all");
        assert_eq!(allow_state(&rows, "c1")["own"], true);
        set_permission_mode(&rows, "c1", "edits").unwrap();
        assert_eq!(permission_mode(&rows, "c1"), "edits");
        assert_eq!(rules(&rows, "c1"), ["Bash:git status"]);
        assert_eq!(permission_mode(&rows, "other"), "edits");
        assert!(set_permission_mode(&rows, "c1", "sometimes").is_err());
    }

    #[test]
    fn allow_everything_from_a_card_wins_and_turning_it_off_returns_to_the_mode() {
        let (rows, card) = (Mem::default(), Card::picks(&["all"], ""));
        set_permission_mode(&rows, "c1", "ask").unwrap();
        assert_eq!(behavior(decide(&rows, "Bash", &bash("npm test"), "c1", "", &card.ask())), "allow");
        assert_eq!(permission_mode(&rows, "c1"), "all");
        set_allow_everything(&rows, "c1", false);
        assert_eq!(permission_mode(&rows, "c1"), "ask");
    }

    #[test]
    fn claude_code_asks_before_edits_only_when_the_chat_asks_before_changes() {
        let rows = Mem::default();
        assert_eq!(claude_permission_mode(&rows, "c1", "acceptEdits"), "acceptEdits");
        assert_eq!(claude_permission_mode(&rows, "c1", ""), "acceptEdits");
        assert_eq!(claude_permission_mode(&rows, "c1", "bypassPermissions"), "bypassPermissions");
        set_permission_mode(&rows, "c1", "ask").unwrap();
        assert_eq!(claude_permission_mode(&rows, "c1", "acceptEdits"), "default");
        set_permission_mode(&rows, "c1", "all").unwrap();
        assert_eq!(claude_permission_mode(&rows, "c1", "acceptEdits"), "acceptEdits");
    }

    #[test]
    fn the_embedded_agent_gate_follows_the_mode() {
        for (mode, tool, destructive, gate) in [
            ("edits", "workspace_write_file", false, "run"),
            ("edits", "workspace_delete_file", false, "run"),
            ("edits", "destroy_entity", true, "refuse"),
            ("edits", "workspace_read_file", false, "run"),
            ("ask", "workspace_edit_file", false, "ask"),
            ("ask", "workspace_move_file", false, "ask"),
            ("ask", "destroy_entity", true, "ask"),
            ("ask", "workspace_read_file", false, "run"),
            ("all", "workspace_write_file", false, "run"),
            ("all", "destroy_entity", true, "run"),
        ] {
            let rows = Mem::default();
            set_permission_mode(&rows, "c1", mode).unwrap();
            assert_eq!(ducky_tool_gate(&rows, "c1", tool, destructive), gate, "{mode} {tool}");
        }
    }

    #[test]
    fn a_ducky_file_edit_card_can_be_always_allowed() {
        let (rows, card) = (Mem::default(), Card::picks(&["always"], ""));
        assert!(approve_ducky_tool(&rows, "c1", "workspace_write_file", &json!({"relative_path": "Verse/game.verse", "content": "x"}), "Ducky", &card.ask()));
        let question = card.asked.borrow()[0].clone();
        assert_eq!((question["prompt"].clone(), question["detail"].clone()), (json!("Allow Ducky to edit this file?"), json!("Verse/game.verse")));
        assert_eq!(question["options"][1]["label"], "Always allow file edits in this chat");
        assert_eq!(rules(&rows, "c1"), ["ducky:edits"]);
        assert!(approve_ducky_tool(&rows, "c1", "workspace_edit_file", &json!({"relative_path": "Verse/other.verse"}), "Ducky", &card.ask()));
        assert_eq!(card.count(), 1);
    }

    #[test]
    fn a_card_that_comes_every_time_takes_only_allow_once_for_a_yes() {
        let once = Card::picks(&["once"], "");
        for _ in 0..2 {
            assert_eq!(approve_each_time("send this email", "gmail_send", "To: sam@example.com", &once.ask()), Ok(()));
        }
        assert_eq!((once.count(), once.ids(1)), (2, vec!["once".to_string(), "deny".to_string()]), "it asks again and offers no way around it");
        let question = once.asked.borrow()[0].clone();
        assert_eq!((&question["prompt"], &question["detail"]), (&json!("Allow the agent to send this email?"), &json!("To: sam@example.com")));
        let answers: [(&[&str], &str, &str); 6] = [(&["deny"], "", "said no"), (&[], "wrong address", "wrong address"), (&[], "", "said no"), (&["once", "deny"], "", "said no"), (&["all"], "", "No approval"), (&["always"], "", "No approval")];
        for (picked, note, says) in answers {
            let refused = approve_each_time("send this email", "gmail_send", "", &Card::picks(picked, note).ask()).unwrap_err();
            assert!(refused.contains(says) && refused.contains("nothing was sent"), "{picked:?} {note}: {refused}");
        }
        for broken in [json!({"error": "panel not running"}), json!({"ok": false, "stopped": true}), json!({"ok": false, "stale": true}), json!("not json"), Value::Null] {
            assert!(approve_each_time("send this email", "gmail_send", "", &|_: Value, _: &str| broken.clone()).is_err(), "{broken}");
        }
    }

    #[test]
    fn ducky_delete_and_destructive_cards_never_offer_always() {
        let (rows, card) = (Mem::default(), Card::picks(&["deny"], ""));
        assert!(!approve_ducky_tool(&rows, "c1", "workspace_delete_file", &json!({"relative_path": "Verse/old.verse"}), "Ducky", &card.ask()));
        assert!(!approve_ducky_tool(&rows, "c1", "destroy_entity", &json!({"entity": "Boss"}), "Ducky", &card.ask()));
        assert_eq!(card.ids(0), ["once", "all", "deny"]);
        assert_eq!(card.ids(1), ["once", "all", "deny"]);
        assert_eq!(card.asked.borrow()[1]["warning"], "This change is hard to undo.");
        assert!(rules(&rows, "c1").is_empty());
        let down = |_: Value, _: &str| json!({"error": "panel not running"});
        assert!(!approve_ducky_tool(&rows, "c1", "destroy_entity", &json!({}), "Ducky", &down));
        let all = Card::picks(&["all"], "");
        assert!(approve_ducky_tool(&rows, "c1", "destroy_entity", &json!({}), "Ducky", &all.ask()));
        assert_eq!(permission_mode(&rows, "c1"), "all");
    }

    #[test]
    fn the_popup_lists_rules_and_removes_them() {
        let rows = Mem::default();
        for rule in ["*", "Bash:git status", "Write:c:/repo/src", "ducky:edits", "WebFetch", SANDBOX_RULE] {
            remember(&rows, "c1", rule);
        }
        assert_eq!(
            allowed_rules(&rows, "c1"),
            json!([
                {"rule": "Bash:git status", "label": "Bash: git status"},
                {"rule": "Write:c:/repo/src", "label": "Write: c:/repo/src"},
                {"rule": "ducky:edits", "label": "Ducky: file edits"},
                {"rule": "WebFetch", "label": "WebFetch"},
                {"rule": "sandbox:commands", "label": "Sandbox: commands"},
            ])
        );
        forget_rule(&rows, "c1", "Write:c:/repo/src");
        assert_eq!(allowed_rules(&rows, "c1").as_array().unwrap().len(), 4);
        clear_rules(&rows, "c1");
        assert_eq!(allowed_rules(&rows, "c1"), json!([]));
        assert_eq!(permission_mode(&rows, "c1"), "all");
    }

    #[test]
    fn the_mode_goes_with_its_chat_and_to_a_recycled_twin() {
        let rows = Mem::default();
        set_permission_mode(&rows, "c1", "ask").unwrap();
        let kept = approvals_of(&rows, "c1");
        forget_chat(&rows, "c1");
        assert_eq!(permission_mode(&rows, "c1"), "edits");
        restore_approvals(&rows, "twin", &kept);
        assert_eq!(permission_mode(&rows, "twin"), "ask");
    }

    #[test]
    fn a_failed_read_of_a_chats_rules_is_retried() {
        let rows = Mem::default();
        remember(&rows, "c-flaky", "*");
        rows.failing_reads.set(2);
        assert_eq!(rules(&rows, "c-flaky"), ["*"]);
        rows.failing_reads.set(3);
        assert!(rules(&rows, "c-flaky").is_empty());
    }

    #[test]
    fn a_card_also_shows_at_the_top_of_its_started_by_links() {
        let rows = Mem::default();
        rows.gone.borrow_mut().insert("deleted".into());
        note_started_by(&rows, "member", "group-lead");
        note_started_by(&rows, "group-lead", "lead");
        note_started_by(&rows, "loop-a", "loop-b");
        note_started_by(&rows, "loop-b", "loop-a");
        note_started_by(&rows, "orphan", "deleted");
        assert_eq!(starter_root(&rows, "member"), "lead");
        assert_eq!(starter_root(&rows, "group-lead"), "lead");
        for alone in ["lead", "stranger", "orphan", ""] {
            assert_eq!(starter_root(&rows, alone), "", "{alone}");
        }
        assert_eq!(starter_root(&rows, "loop-a"), "loop-b");
    }

    #[test]
    fn an_unsaved_rule_says_so_and_a_saved_one_is_unchanged() {
        let (rows, card) = (Mem::default(), Card::picks(&["always"], ""));
        rows.writes_fail.set(true);
        assert_eq!(decide(&rows, "Bash", &bash("git status"), "c-unsaved", "", &card.ask()), json!({"behavior": "allow", "updatedInput": {"command": "git status"}, "saved": false}));
        rows.writes_fail.set(false);
        assert_eq!(decide(&rows, "Bash", &bash("git status"), "c-saved", "", &card.ask()), json!({"behavior": "allow", "updatedInput": {"command": "git status"}}));
        assert_eq!(rules(&rows, "c-saved"), ["Bash:git status"]);
    }
}
