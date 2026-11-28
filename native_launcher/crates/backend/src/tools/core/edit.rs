//! `workspace_write_file`, `workspace_edit_file`, `workspace_multi_edit` and
//! `workspace_replace_lines` (`system.py`, `workspace_code.py`), written through R3's
//! pipeline with the writer the panel process builds (`workspace_bootstrap.install`):
//! the caller's lane from its team's roster, the lane mode, the change journal.
//!
//! Each write also goes to the file history and the editor ([`super::observers`]).
//! `workspace_move_file` / `workspace_delete_file` stay Python's: they go through the
//! panel's trash and, with UEFN open, Epic's VerseToolset, neither here yet.

use std::path::Path;
use std::sync::Arc;

use serde_json::{json, Map, Value};

use super::read::{read_text, require_file};
use super::{answer, arg_bool, arg_int, arg_str, tool_json, Access, REPOS};
use crate::files::diff::splitlines;
use crate::files::journal::Ledger;
use crate::files::lanes::{self, Env, LanePolicy};
use crate::files::paths::{content_hash, sandboxes_root};
use crate::files::writer::{self, Change, Ctx, Op, WriteResult, Writer};
use crate::store::pyjson::{pystr, truthy};

/// `identity.WRITER_KEYS` in order, without `source` and `tool`.
const WRITER_KEYS: [&str; 7] = ["run_id", "conv_id", "profile_id", "ducky_name", "model", "group_id", "coding_agent"];

fn field(identity: &Value, name: &str) -> String {
    identity.get(name).filter(|v| truthy(v)).map(pystr).unwrap_or_default().trim().to_string()
}

/// `lanes.lane_for_member`: the member's lane from its hub's roster; None when it is no
/// member or has no lane (as Python, a lookup that fails governs nothing). A lane without
/// `lane_root` is anchored to the project the hub chat is stored under (`_hub_project`).
async fn lane_for(conv_id: &str, env: &Env) -> Option<Vec<String>> {
    let chats = REPOS.chats().await.ok()?;
    let who = REPOS.who().await.ok()?;
    let conv = chats.conv_get(who.clone(), conv_id.to_string(), None, false).await.ok()??;
    let parent = field(&conv, "parent_conv_id");
    if parent.is_empty() {
        return None;
    }
    let hub = chats.conv_get(who.clone(), parent.clone(), None, false).await.ok()??;
    if !hub.get("is_group").is_some_and(truthy) {
        return None;
    }
    let member = hub["group_members"].as_array()?.iter().find(|m| m.get("member_conv_id").map(pystr).unwrap_or_default() == conv_id)?;
    let lane = lanes::stored_lane(member.get("write_allowed"))?;
    let mut root = field(member, "lane_root");
    if root.is_empty() {
        let slug = chats.conv_project_id(who.id, parent).await.ok().flatten().unwrap_or_default();
        root = hub_project(env, &slug);
    }
    lanes::anchor_lane(env, Some(&lane), &root)
}

/// The tick gate's `resolve_lane(chat)`: the member's lane and the roots a write would see.
/// None (no lane, or a lookup that fails) lets the tick through, as Python's gate does.
pub(crate) async fn tick_lane(identity: &Value, conv_id: &str) -> Option<(Env, Vec<String>)> {
    let access = Access::of(identity).await.ok()?;
    let writer = &access.writer;
    let roots = std::iter::once(&writer.root).chain(&writer.other_roots).map(|r| r.to_string_lossy().into_owned());
    let env = Env::new(roots.collect::<Vec<_>>(), &sandboxes_root().to_string_lossy());
    let lane = lane_for(conv_id, &env).await?;
    Some((env, lane))
}

/// `_hub_project`: the project root whose slug the hub chat is stored under; "" for a
/// projectless or unknown one (the lane keeps its old meaning).
fn hub_project(env: &Env, slug: &str) -> String {
    if slug.is_empty() || slug == "_no_project" {
        return String::new();
    }
    env.roots.iter().find(|r| crate::api::project_paths::project_slug(r) == slug).cloned().unwrap_or_default()
}

/// The chat is set to "Ask before changes" and no "Allow everything" covers it
/// (`permission_mode == ask`). A row that can't be read counts as asking: the person asked
/// to be asked, so never write unasked.
async fn asks_first(conv_id: &str) -> bool {
    let Ok(store) = REPOS.store().await else { return true };
    let asks = match crate::store::kv::get_doc(store, "workspace_state", format!("agent_mode:{conv_id}")).await {
        Ok(doc) => doc.as_ref().and_then(Value::as_str) == Some("ask"),
        Err(_) => true,
    };
    if !asks {
        return false;
    }
    let (rows, conv) = (crate::tools::panel::permission::Kv::open().await, conv_id.to_string());
    let everything = tokio::task::spawn_blocking(move || crate::tools::panel::permission::allows_everything(&rows, &conv));
    !everything.await.unwrap_or(false)
}

/// The pipeline and who is writing, for one call.
pub struct Writing {
    pub access: Access,
    pub writer: Arc<Writer>,
    pub ctx: Option<Ctx>,
    identity: Value,
}

impl Writing {
    pub async fn of(identity: &Value) -> Result<Writing, String> {
        let access = Access::of(identity).await?;
        let mut writer = access.writer.clone();
        let roots = std::iter::once(&writer.root).chain(&writer.other_roots).map(|r| r.to_string_lossy().into_owned());
        let env = Env::new(roots.collect::<Vec<_>>(), &sandboxes_root().to_string_lossy());
        let saved = access.settings.get("write_lanes_mode").map(pystr).unwrap_or_default().trim().to_lowercase();
        let mode = if [lanes::MODE_OFF, lanes::MODE_SHADOW, lanes::MODE_ENFORCE].contains(&saved.as_str()) { saved } else { lanes::MODE_SHADOW.into() };
        let journaled = access.settings.get("changeset_journal_enabled").is_none_or(truthy);
        if journaled {
            let store = REPOS.store().await.map_err(|err| err.to_string())?.clone();
            writer.journal = Some(Ledger::new(store, tokio::runtime::Handle::current()));
        }
        let (conv_id, run_id) = (field(identity, "conv_id"), field(identity, "run_id"));
        let ctx = if conv_id.is_empty() && run_id.is_empty() {
            None
        } else {
            let agent = field(identity, "coding_agent");
            Some(Ctx {
                lane: if conv_id.is_empty() { None } else { lane_for(&conv_id, &env).await },
                ask_before_changes: !conv_id.is_empty() && asks_first(&conv_id).await,
                leader_conv_id: field(identity, "leader_conv_id"),
                coding_agent: if agent.is_empty() { "ducky".into() } else { agent },
                run_id,
                ..Ctx::agent(&conv_id)
            })
        };
        writer.policies.push(Arc::new(LanePolicy { mode, env }));
        writer.observers.push(Arc::new(super::observers::FileHistory));
        writer.observers.push(Arc::new(super::observers::EditorSync));
        Ok(Writing { access, writer: Arc::new(writer), ctx, identity: identity.clone() })
    }

    /// `identity.current_writer(tool=...)`: the journal's attribution.
    fn meta(&self, tool: &str) -> Map<String, Value> {
        let mut out = Map::new();
        out.insert("source".into(), json!(if self.ctx.is_some() { writer::SOURCE_AGENT } else { writer::SOURCE_USER }));
        for key in WRITER_KEYS {
            let value = match (key, &self.ctx) {
                (_, None) => String::new(),
                ("coding_agent", Some(ctx)) => ctx.coding_agent.clone(),
                _ => field(&self.identity, key),
            };
            out.insert(key.into(), json!(value));
        }
        out.insert("tool".into(), json!(tool));
        out
    }

    /// `write_text`: one text file through the pipeline.
    pub async fn write(&self, path: &str, op: Op, tool: &str) -> Result<WriteResult, String> {
        let change = Change { op, path: path.to_string(), tool: tool.into(), ctx: self.ctx.clone(), writer: self.meta(tool) };
        writer::apply(self.writer.clone(), change).await.map_err(|err| err.to_string())
    }
}

/// `path_arg`: the file a tool works on, from `relative_path` and `path=`.
pub fn path_arg(relative_path: &str, path: &str) -> Result<String, String> {
    let (mut rel, alias) = (relative_path.trim().to_string(), path.trim().to_string());
    if matches!(rel.as_str(), "." | "./" | ".\\") {
        rel.clear();
    }
    if rel.is_empty() && alias.is_empty() {
        return Err("relative_path is required (path= also accepted)".into());
    }
    if rel.is_empty() || alias.is_empty() {
        return Ok(if rel.is_empty() { alias } else { rel });
    }
    let (a, b) = (rel.replace('\\', "/"), alias.replace('\\', "/"));
    if a == b {
        return Ok(rel);
    }
    for (longer, shorter) in [(&a, &b), (&b, &a)] {
        if longer.starts_with(&format!("{}/", shorter.trim_end_matches('/'))) || longer.ends_with(&format!("/{shorter}")) {
            return Ok(longer.clone());
        }
    }
    let is_file_name = |p: &str| {
        let name = p.trim_end_matches('/').rsplit('/').next().unwrap_or_default();
        name.trim_start_matches('.').contains('.')
    };
    if is_file_name(&a) != is_file_name(&b) {
        let (folder, name) = if is_file_name(&a) { (&b, &a) } else { (&a, &b) };
        let drive = name.len() > 1 && name.as_bytes()[0].is_ascii_alphabetic() && name.as_bytes()[1] == b':';
        if !Path::new(name.as_str()).is_absolute() && !drive {
            return Ok(format!("{}/{name}", folder.trim_end_matches('/')));
        }
    }
    Err("relative_path and path name different files: pass only one of them".into())
}

/// `_current_text`.
#[allow(clippy::disallowed_methods)] // inside spawn_blocking
fn current_text(access: &Access, path: &str) -> Result<String, String> {
    read_text(&require_file(access, path)?).map_err(|err| err.to_string())
}

/// `_uses_crlf`.
#[allow(clippy::disallowed_methods)] // inside spawn_blocking
fn uses_crlf(access: &Access, path: &str) -> Result<bool, String> {
    use std::io::Read;
    let mut head = Vec::new();
    std::fs::File::open(require_file(access, path)?).and_then(|f| f.take(65536).read_to_end(&mut head)).map_err(|err| err.to_string())?;
    Ok(head.windows(2).any(|w| w == b"\r\n"))
}

/// `str.splitlines(keepends=True)`.
fn lines_keepends(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let (mut start, mut chars) = (0, text.char_indices().peekable());
    while let Some((at, c)) = chars.next() {
        if !matches!(c, '\n' | '\r' | '\u{b}' | '\u{c}' | '\u{1c}' | '\u{1d}' | '\u{1e}' | '\u{85}' | '\u{2028}' | '\u{2029}') {
            continue;
        }
        let mut end = at + c.len_utf8();
        if c == '\r' && chars.peek().is_some_and(|(_, next)| *next == '\n') {
            chars.next();
            end += 1;
        }
        out.push(&text[start..end]);
        start = end;
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

/// `_apply_edit`: (the new text, replacements).
fn apply_edit(text: &str, old_text: &str, new_text: &str, replace_all: bool, label: &str) -> Result<(String, usize), String> {
    if old_text.is_empty() {
        let lines = splitlines(text).len();
        return Err(format!(
            "{label}old_text is required on a file that has text. To add text at the end, use workspace_replace_lines with start_line={}, end_line={lines}; to replace the whole file use workspace_write_file.",
            lines + 1
        ));
    }
    let (old, new) = (old_text.replace("\r\n", "\n"), new_text.replace("\r\n", "\n"));
    if old == new {
        return Err(format!("{label}old_text and new_text are the same: nothing to change"));
    }
    let count = text.matches(old.as_str()).count();
    if count == 0 {
        return Err(format!("{label}old_text is not in the file. Read the exact lines with workspace_read_file (start_line/end_line) and copy them, spaces included."));
    }
    if count > 1 && !replace_all {
        return Err(format!("{label}old_text appears {count} times. Add surrounding lines so it is unique, or pass replace_all=true."));
    }
    Ok(if replace_all { (text.replace(old.as_str(), &new), count) } else { (text.replacen(old.as_str(), &new, 1), 1) })
}

/// The journal's fields every write tool passes on.
fn pass_on(result: &WriteResult, payload: &mut Map<String, Value>) {
    let more = result.to_payload();
    for key in ["changeset", "in_lane", "warning"] {
        if let Some(value) = more.get(key) {
            payload.insert(key.into(), value.clone());
        }
    }
}

/// One edit planned off the async workers: what to write and what to report.
struct Planned {
    path: String,
    before: String,
    after: String,
    extra: Vec<(&'static str, Value)>,
    create: bool,
    /// The file on disk uses CRLF: the edit, made on `\n` text, is saved back so.
    crlf: bool,
}

/// `_write_edit`.
async fn write_edit(writing: &Writing, planned: Planned, tool: &str, pretty: bool) -> Result<String, String> {
    let Planned { path, before, mut after, extra, create, crlf } = planned;
    if crlf {
        after = after.replace("\r\n", "\n").replace('\n', "\r\n");
    }
    let op = if create { Op::Create { content: after } } else { Op::Write { content: after, expected_hash: Some(content_hash(&before)) } };
    let result = writing.write(&path, op, tool).await?;
    let mut payload = Map::new();
    payload.insert("path".into(), json!(result.abs_path.to_string_lossy()));
    payload.insert("relative_path".into(), json!(result.path));
    for (key, value) in extra {
        payload.insert(key.into(), value);
    }
    payload.insert("lines_added".into(), json!(result.lines_added));
    payload.insert("lines_removed".into(), json!(result.lines_removed));
    pass_on(&result, &mut payload);
    Ok(tool_json(&Value::Object(payload), pretty))
}

/// Plan off the async workers, then write.
async fn edit(tool: &'static str, identity: Value, args: Value, plan: fn(&Access, &Value) -> Result<Planned, String>) -> Value {
    let out = async {
        let writing = Writing::of(&identity).await?;
        let pretty = arg_bool(&args, "pretty");
        let (writing, planned) = tokio::task::spawn_blocking(move || {
            let planned = plan(&writing.access, &args).and_then(|mut planned| {
                planned.crlf = !planned.create && uses_crlf(&writing.access, &planned.path)?;
                Ok(planned)
            });
            (writing, planned)
        })
        .await
        .map_err(|err| err.to_string())?;
        write_edit(&writing, planned?, tool, pretty).await
    };
    answer(tool, out.await)
}

fn file_of(args: &Value) -> Result<String, String> {
    path_arg(&arg_str(args, "relative_path"), &arg_str(args, "path"))
}

fn text_arg(args: &Value, name: &str) -> String {
    args.get(name).map(|v| if v.is_string() { v.as_str().unwrap_or_default().to_string() } else if truthy(v) { pystr(v) } else { String::new() }).unwrap_or_default()
}

fn plan_edit(access: &Access, args: &Value) -> Result<Planned, String> {
    let path = file_of(args)?;
    let (old, new) = (text_arg(args, "old_text"), text_arg(args, "new_text"));
    if old.is_empty() {
        // Agents told "add this line, creating the file if needed" send exactly this.
        let full = access.resolve(&path)?;
        if full.symlink_metadata().is_err() {
            return Ok(Planned { path, before: String::new(), after: new, extra: vec![("created", json!(true))], create: true, crlf: false });
        }
        if full.is_file() && current_text(access, &path)?.is_empty() {
            return Ok(Planned { path, before: String::new(), after: new, extra: vec![("replacements", json!(1))], create: false, crlf: false });
        }
    }
    let text = current_text(access, &path)?;
    let (after, count) = apply_edit(&text, &old, &new, arg_bool(args, "replace_all"), "")?;
    Ok(Planned { path, before: text, after, extra: vec![("replacements", json!(count))], create: false, crlf: false })
}

fn plan_multi_edit(access: &Access, args: &Value) -> Result<Planned, String> {
    let edits = match args.get("edits") {
        Some(Value::Array(edits)) if !edits.is_empty() => edits,
        _ => return Err("edits is required: a list of {old_text, new_text}".into()),
    };
    let path = file_of(args)?;
    let text = current_text(access, &path)?;
    let (mut after, mut total) = (text.clone(), 0);
    for (n, edit) in edits.iter().enumerate() {
        let n = n + 1;
        if !edit.is_object() {
            return Err(format!("edit {n} must be an object with old_text and new_text"));
        }
        // Claude models send each edit the way their own Edit tool takes it.
        let pick = |a: &str, b: &str| edit.get(a).or_else(|| edit.get(b)).filter(|v| truthy(v)).map(pystr).unwrap_or_default();
        let (old, new) = (pick("old_text", "old_string"), pick("new_text", "new_string"));
        let (next, count) = apply_edit(&after, &old, &new, edit.get("replace_all").is_some_and(truthy), &format!("edit {n}: "))?;
        after = next;
        total += count;
    }
    Ok(Planned { path, before: text, after, extra: vec![("edits", json!(edits.len())), ("replacements", json!(total))], create: false, crlf: false })
}

fn plan_replace_lines(access: &Access, args: &Value) -> Result<Planned, String> {
    let path = file_of(args)?;
    let text = current_text(access, &path)?;
    let lines = lines_keepends(&text);
    let total = lines.len() as i64;
    let (start, end) = (arg_int(args, "start_line")?, arg_int(args, "end_line")?);
    if start < 1 || start > total + 1 || end < start - 1 || end > total {
        return Err(format!("Line range {start}-{end} is outside the file (1-{total})."));
    }
    let mut block = text_arg(args, "new_text").replace("\r\n", "\n");
    if !block.is_empty() && !block.ends_with('\n') && (end < total || text.ends_with('\n')) {
        block.push('\n');
    }
    if !block.is_empty() && start == total + 1 && !text.is_empty() && !text.ends_with('\n') {
        block.insert(0, '\n');
    }
    let after = format!("{}{block}{}", lines[..(start - 1) as usize].concat(), lines[end as usize..].concat());
    let replaced = if end >= start { format!("{start}-{end}") } else { format!("inserted before {start}") };
    Ok(Planned { path, before: text, after, extra: vec![("replaced_lines", json!(replaced))], create: false, crlf: false })
}

pub async fn workspace_edit_file(args: Value, identity: Value) -> Value {
    edit("workspace_edit_file", identity, args, plan_edit).await
}

pub async fn workspace_multi_edit(args: Value, identity: Value) -> Value {
    edit("workspace_multi_edit", identity, args, plan_multi_edit).await
}

pub async fn workspace_replace_lines(args: Value, identity: Value) -> Value {
    edit("workspace_replace_lines", identity, args, plan_replace_lines).await
}

const REWRITE_TIP_CHARS: usize = 8_000;

/// `rewrite_tip`: a note when a big file was rewritten whole to change a small part.
fn rewrite_tip(content: &str, added: usize, removed: usize) -> String {
    if content.chars().count() < REWRITE_TIP_CHARS || removed == 0 {
        return String::new();
    }
    let total = content.matches('\n').count() + 1;
    let changed = added.max(removed);
    if changed * 10 >= total * 3 {
        return String::new();
    }
    format!("Only {changed} of {total} lines changed: next time use workspace_edit_file / workspace_multi_edit. A whole-file write stays in your context and is re-read on every call.")
}

/// `_without_empty`: dict fields that are None, "", [] or {} left out, nested dicts too.
fn without_empty(value: Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .filter(|(_, v)| !(v.is_null() || v.as_str() == Some("") || v.as_array().is_some_and(Vec::is_empty) || v.as_object().is_some_and(Map::is_empty)))
                .map(|(k, v)| (k, without_empty(v)))
                .collect(),
        ),
        other => other,
    }
}

pub async fn workspace_write_file(args: Value, identity: Value) -> Value {
    let out = async {
        let path = file_of(&args)?;
        let content = text_arg(&args, "content");
        let writing = Writing::of(&identity).await?;
        let result = writing.write(&path, Op::Write { content: content.clone(), expected_hash: None }, "workspace_write_file").await?;
        let mut payload = Map::new();
        payload.insert("relative_path".into(), json!(result.path));
        payload.insert("bytes_written".into(), json!(result.bytes_written));
        payload.insert("lines_added".into(), json!(result.lines_added));
        payload.insert("lines_removed".into(), json!(result.lines_removed));
        pass_on(&result, &mut payload);
        let tip = rewrite_tip(&content, result.lines_added, result.lines_removed);
        if !tip.is_empty() {
            payload.insert("tip".into(), json!(tip));
        }
        if result.path.to_lowercase().ends_with(".verse") {
            // Findings only, never blocking the write: the effect / using / API mistakes the
            // offline LSP scan cannot see.
            let abs = result.abs_path.to_string_lossy().into_owned();
            let lint = tokio::task::spawn_blocking(move || super::verse_lint::lint_verse(&content, &abs, None));
            if let Ok(findings) = lint.await {
                payload.insert("lint".into(), super::verse_lint::summarize_findings(&findings));
                if !findings.is_empty() {
                    payload.insert(
                        "next".into(),
                        json!("Fix lint findings, then workspace_list_verse_errors; run workspace_compile_verse before any wire_*/set_verse_editable/set_npc_definition_behavior"),
                    );
                }
            }
        }
        Ok(tool_json(&without_empty(Value::Object(payload)), arg_bool(&args, "pretty")))
    };
    answer("workspace_write_file", out.await)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lane_with_no_root_is_anchored_to_the_hub_project() {
        let dir = std::env::temp_dir().join("ducky-hub-project-3f1a");
        let root = dir.to_string_lossy().replace('\\', "/");
        let env = Env::new([root.clone()], "");
        let slug = crate::api::project_paths::project_slug(&env.roots[0]);
        assert_eq!(hub_project(&env, &slug), env.roots[0]);
        assert_eq!(hub_project(&env, "_no_project"), "");
        assert_eq!(hub_project(&env, "other_0123"), "");
    }

    #[test]
    fn path_arg_joins_a_folder_and_a_name() {
        assert_eq!(path_arg("Content/Test", "x.verse").unwrap(), "Content/Test/x.verse");
        assert_eq!(path_arg("src/a.py", "a.py").unwrap(), "src/a.py");
        assert_eq!(path_arg(".", "b.txt").unwrap(), "b.txt");
        assert!(path_arg("a.py", "b.py").is_err());
        assert!(path_arg("", "").is_err());
    }

    #[test]
    fn edits_replace_once_or_all_and_refuse_what_python_refuses() {
        assert_eq!(apply_edit("a b a", "a", "c", false, "").unwrap_err(), "old_text appears 2 times. Add surrounding lines so it is unique, or pass replace_all=true.");
        assert_eq!(apply_edit("a b a", "a", "c", true, "").unwrap(), ("c b c".to_string(), 2));
        assert_eq!(apply_edit("x\ny\n", "x\r\n", "z\n", false, "").unwrap(), ("z\ny\n".to_string(), 1));
        assert!(apply_edit("one\ntwo", "", "z", false, "edit 1: ").unwrap_err().starts_with("edit 1: old_text is required on a file that has text. To add text at the end, use workspace_replace_lines with start_line=3, end_line=2;"));
    }

    #[test]
    fn lines_keep_their_ends_as_python_splits_them() {
        assert_eq!(lines_keepends("a\nb\r\nc"), vec!["a\n", "b\r\n", "c"]);
        assert_eq!(lines_keepends(""), Vec::<&str>::new());
        assert_eq!(lines_keepends("a\u{2028}b\n"), vec!["a\u{2028}", "b\n"]);
    }

    #[test]
    fn a_small_change_to_a_big_file_gets_the_tip() {
        let big = "x\n".repeat(5000);
        assert!(rewrite_tip(&big, 1, 1).starts_with("Only 1 of 5001 lines changed"));
        assert_eq!(rewrite_tip("short", 1, 1), "");
        assert_eq!(without_empty(json!({"a": "", "b": 0, "c": {"d": null, "e": 1}, "f": []})), json!({"b": 0, "c": {"e": 1}}));
    }
}
