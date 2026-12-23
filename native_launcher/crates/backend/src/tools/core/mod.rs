//! Core tools (`backend/tools/core/`): file reads and read-only git so far.
//!
//! What every one shares: the caller's [`Access`] (its project, the person's other
//! projects and the AI ignore rules, resolved by R3's `files` code), and the result
//! shapes FastMCP gives a `str` tool and a raised error.

pub mod changesets;
pub mod code;
pub mod edit;
pub mod git;
pub mod hints;
pub mod lend;
pub mod listener;
pub mod listing;
pub mod observers;
pub mod read;
pub mod search;
pub mod self_care;
pub mod spill;
pub mod token_audit;
pub mod verse_lint;
pub mod window;

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use serde_json::{json, Map, Value};

use crate::api::project_paths::{documents_dir, Known};
use crate::files::ignore::IgnorePolicy;
use crate::files::paths::real_path;
use crate::files::writer::Writer;
use crate::store::http::Repos;
use crate::store::projects;
use crate::store::pyjson::{pystr, truthy};

/// The store this process's tools read settings and projects from.
pub(crate) static REPOS: LazyLock<Repos> = LazyLock::new(|| Repos::new(crate::app_data_dir()));

/// A `str` tool's answer.
pub fn text(text: impl Into<String>) -> Value {
    json!({"content": [{"type": "text", "text": text.into()}], "isError": false})
}

/// A tool that raised: FastMCP's `ToolError` text, which the server sends as an error result.
pub fn error(tool: &str, message: impl std::fmt::Display) -> Value {
    json!({"content": [{"type": "text", "text": format!("Error executing tool {tool}: {message}")}], "isError": true})
}

/// One tool's answer from its work: text, or the error it raised.
pub fn answer(tool: &str, out: Result<String, String>) -> Value {
    match out {
        Ok(out) => text(out),
        Err(message) => error(tool, message),
    }
}

/// `tool_json`: `json.dumps(obj, separators=(",", ":"), ensure_ascii=False, indent=2 if pretty)`.
pub fn tool_json(value: &Value, pretty: bool) -> String {
    if !pretty {
        return value.to_string();
    }
    let mut out = Vec::new();
    let mut ser = serde_json::Serializer::with_formatter(&mut out, PyIndent(serde_json::ser::PrettyFormatter::with_indent(b"  ")));
    serde::Serialize::serialize(value, &mut ser).expect("a JSON value serializes");
    String::from_utf8(out).expect("serde_json writes UTF-8")
}

/// Python's indent with `separators=(",", ":")`: no space after a key's colon.
struct PyIndent<'a>(serde_json::ser::PrettyFormatter<'a>);

impl serde_json::ser::Formatter for PyIndent<'_> {
    fn begin_array<W: ?Sized + std::io::Write>(&mut self, w: &mut W) -> std::io::Result<()> {
        self.0.begin_array(w)
    }
    fn end_array<W: ?Sized + std::io::Write>(&mut self, w: &mut W) -> std::io::Result<()> {
        self.0.end_array(w)
    }
    fn begin_array_value<W: ?Sized + std::io::Write>(&mut self, w: &mut W, first: bool) -> std::io::Result<()> {
        self.0.begin_array_value(w, first)
    }
    fn end_array_value<W: ?Sized + std::io::Write>(&mut self, w: &mut W) -> std::io::Result<()> {
        self.0.end_array_value(w)
    }
    fn begin_object<W: ?Sized + std::io::Write>(&mut self, w: &mut W) -> std::io::Result<()> {
        self.0.begin_object(w)
    }
    fn end_object<W: ?Sized + std::io::Write>(&mut self, w: &mut W) -> std::io::Result<()> {
        self.0.end_object(w)
    }
    fn begin_object_key<W: ?Sized + std::io::Write>(&mut self, w: &mut W, first: bool) -> std::io::Result<()> {
        self.0.begin_object_key(w, first)
    }
    fn begin_object_value<W: ?Sized + std::io::Write>(&mut self, w: &mut W) -> std::io::Result<()> {
        w.write_all(b":")
    }
    fn end_object_value<W: ?Sized + std::io::Write>(&mut self, w: &mut W) -> std::io::Result<()> {
        self.0.end_object_value(w)
    }
}

/// `str(args.get(name) or "")`.
pub fn arg_str(args: &Value, name: &str) -> String {
    args.get(name).filter(|v| truthy(v)).map(pystr).unwrap_or_default()
}

/// An `int` argument as pydantic takes it: a number, a bool, or a number's text.
pub fn arg_int(args: &Value, name: &str) -> Result<i64, String> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(0),
        Some(Value::Bool(b)) => Ok(*b as i64),
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().filter(|f| f.fract() == 0.0).map(|f| f as i64)).ok_or_else(|| format!("{name}: not an integer")),
        Some(Value::String(s)) => s.trim().parse().map_err(|_| format!("{name}: not an integer")),
        Some(_) => Err(format!("{name}: not an integer")),
    }
}

/// A `bool` argument as pydantic takes it.
pub fn arg_bool(args: &Value, name: &str) -> bool {
    match args.get(name) {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => matches!(s.trim().to_lowercase().as_str(), "true" | "1" | "yes" | "on" | "y" | "t"),
        _ => false,
    }
}

/// What a caller's file tools reach (`bridge.client.workspace_roots`, `known_project_roots`,
/// `run_folders.granted` and `ai_ignore.current_policy`), resolved through R3's write
/// pipeline rules.
pub struct Access {
    pub writer: Writer,
    /// The person's settings, as read for this call.
    pub settings: Map<String, Value>,
    /// The calling chat ('' for the panel and tools called with no chat).
    pub conv_id: String,
}

/// `workspace_roots`: the identity's workspace folders, then its project root, then the
/// panel's open project.
fn workspace_roots(identity: &Value, settings: &Map<String, Value>) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Some(Value::Array(folders)) = identity["workspace_folders"].as_str().and_then(|raw| serde_json::from_str(raw).ok()) {
        roots.extend(folders.iter().filter(|f| truthy(f)).map(|f| real_path(Path::new(&pystr(f)))));
    }
    if let Some(root) = identity["project_root"].as_str().map(str::trim).filter(|r| !r.is_empty()) {
        roots.push(real_path(Path::new(root)));
    }
    if roots.is_empty() {
        let panel = settings.get("uefn_project_root").map(pystr).unwrap_or_default();
        if !panel.trim().is_empty() {
            roots.push(real_path(Path::new(panel.trim())));
        }
    }
    let mut unique = Vec::new();
    for root in roots {
        if !unique.contains(&root) {
            unique.push(root);
        }
    }
    unique
}

/// The calling chat's own sandbox (`sandbox_open`'s folders): its file tools reach it like a
/// project. Another chat's sandbox stays out.
fn own_sandbox(identity: &Value) -> Option<PathBuf> {
    let conv_id = identity["conv_id"].as_str().map(str::trim).filter(|id| !id.is_empty())?;
    crate::sandbox::paths::sandbox_dir(conv_id, false).ok()
}

/// `run_folders.granted`: the folders outside the person's projects this chat may use now:
/// a workflow step's, the ones the person always allowed, and one they allowed a moment ago
/// ([`lend`]). None without a chat.
async fn lent_folders(conv_id: &str) -> Vec<PathBuf> {
    if conv_id.is_empty() {
        return Vec::new();
    }
    let (rows, conv) = (crate::tools::panel::permission::Kv::open().await, conv_id.to_string());
    // The rows read ducky.db blocking, and the loans are a small file.
    let read = move || {
        let approved = crate::tools::panel::permission::approved_folders(&rows, &conv);
        crate::agent_host::run_folders::granted(&crate::app_data_dir(), &conv, &approved)
    };
    tokio::task::spawn_blocking(read).await.unwrap_or_default().into_iter().map(PathBuf::from).collect()
}

impl Access {
    /// The caller's access, or the error every file tool answers when the rules can't be
    /// read (the ignore rules fail closed).
    pub async fn of(identity: &Value) -> Result<Access, String> {
        let failed = |err: crate::store::Error| format!("AI file protection is unavailable: {err}");
        let settings = REPOS.settings().await.map_err(failed)?.load_fields().await.map_err(failed)?;
        let store = REPOS.store().await.map_err(failed)?;
        let opened = projects::opened_rows(store).await.map_err(failed)?.into_iter().map(|(path, _)| path).collect();
        let removed = projects::removed_paths(store).await.map_err(failed)?;
        let roots = workspace_roots(identity, &settings);
        let sandbox = own_sandbox(identity);
        let conv_id = identity["conv_id"].as_str().map(str::trim).unwrap_or_default().to_string();
        let lent = lent_folders(&conv_id).await;
        tokio::task::spawn_blocking(move || {
            let known = Known { opened, removed, documents: documents_dir(), ..Known::default() };
            let mut others: Vec<PathBuf> = roots.iter().skip(1).cloned().collect();
            others.extend(known.roots().iter().map(|root| real_path(Path::new(root))));
            others.extend(sandbox.filter(|dir| dir.is_dir()).map(|dir| real_path(&dir)));
            for folder in lent.iter().map(|folder| real_path(folder)) {
                if !others.contains(&folder) {
                    others.push(folder);
                }
            }
            let root = roots.first().cloned().unwrap_or_default();
            let all: Vec<PathBuf> = roots.iter().chain(&others).cloned().collect();
            let ignore = IgnorePolicy::from_settings(&settings, all)?;
            let writer = Writer { other_roots: others, ignore, ..if root.as_os_str().is_empty() { Writer::default() } else { Writer::for_root(&root) } };
            Ok(Access { writer, settings, conv_id })
        })
        .await
        .map_err(|stopped| stopped.to_string())?
    }

    pub fn root(&self) -> &Path {
        &self.writer.root
    }

    pub fn strict(&self) -> bool {
        self.writer.ignore.strict
    }

    /// `resolve_workspace_path`: the full path, confined to a project and never a file the
    /// ignore rules name. "." (or nothing) is the open project itself.
    pub fn resolve(&self, path: &str) -> Result<PathBuf, String> {
        let p = path.trim();
        if matches!(p, "" | "." | "./" | ".\\") {
            if self.root().as_os_str().is_empty() {
                return Err("No project is selected, so a relative path has nowhere to go. Pass a full path (ducky_list_projects gives every project's folder).".into());
            }
            self.writer.ignore.require(self.root())?;
            return Ok(self.root().to_path_buf());
        }
        // A project's own folder (any project, open or not) is readable; the writer's
        // resolve refuses it because nothing may be written AS a project root.
        if let Some(root) = project_root_named(p, [self.root()].into_iter().chain(self.writer.other_roots.iter().map(PathBuf::as_path))) {
            self.writer.ignore.require(&root)?;
            return Ok(root);
        }
        let (_, full, _) = self.writer.resolve(p)?;
        self.writer.ignore.require(&full)?;
        Ok(full)
    }

    /// `chat_file_path`: a file saved in a chat (attachments, screenshots) under Ducky's
    /// data folder, outside every project; reads only. `None` when `raw` is not one.
    pub fn chat_file(&self, raw: &str) -> Result<Option<PathBuf>, String> {
        if raw.is_empty() || !Path::new(raw).is_absolute() {
            return Ok(None);
        }
        let full = real_path(Path::new(raw));
        let chats = real_path(&crate::app_data_dir().join("chats"));
        let Some(rel) = crate::files::paths::rel_from_root(&full, &chats) else { return Ok(None) };
        if let Some(owner) = chat_of(&rel).filter(|owner| !self.conv_id.is_empty() && owner != &self.conv_id) {
            return Err(format!("That file belongs to another chat ({owner}): a chat reads only its own attachments."));
        }
        self.writer.ignore.require(&full)?;
        Ok(Some(full))
    }

    /// `_rel`: relative inside the open project, else the full path, with / separators.
    pub fn shown(&self, full: &Path) -> String {
        match crate::files::paths::rel_from_root(full, self.root()).filter(|_| !self.root().as_os_str().is_empty()) {
            Some(rel) => rel,
            None => full.to_string_lossy().replace('\\', "/"),
        }
    }
}

/// The chat a file under `chats/` belongs to: the folder after `conversations/`.
fn chat_of(rel: &str) -> Option<String> {
    let mut parts = rel.split(['/', '\\']);
    parts.by_ref().find(|part| *part == "conversations")?;
    parts.next().filter(|id| !id.is_empty()).map(str::to_string)
}

/// `raw` when it is a full path naming one of `roots` itself.
fn project_root_named<'a>(raw: &str, roots: impl IntoIterator<Item = &'a Path>) -> Option<PathBuf> {
    if !Path::new(raw).is_absolute() {
        return None;
    }
    let full = real_path(Path::new(raw));
    roots.into_iter().filter(|r| !r.as_os_str().is_empty()).find(|r| crate::files::paths::rel_from_root(&full, r).as_deref() == Some(".")).map(Path::to_path_buf)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    /// An id the caller left out is null, and `pystr` makes that "None": a question went to a
    /// chat of that name, which no window shows, and the call waited forever.
    #[test]
    fn a_callers_ids_are_read_with_arg_str() {
        let (mut folders, mut found) = (vec![std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src")], Vec::new());
        while let Some(folder) = folders.pop() {
            for path in std::fs::read_dir(folder).unwrap().flatten().map(|entry| entry.path()) {
                if path.is_dir() {
                    folders.push(path);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    let text = std::fs::read_to_string(&path).unwrap();
                    let ids = ["conv_id", "run_id", "group_id"];
                    if ["who", "identity"].iter().any(|caller| ids.iter().any(|id| text.contains(&format!("pystr(&{caller}[\"{id}\"])")))) {
                        found.push(path);
                    }
                }
            }
        }
        assert!(found.is_empty(), "read a caller's ids with arg_str: {found:?}");
        assert_eq!((super::arg_str(&json!({}), "conv_id"), super::arg_str(&json!({"conv_id": null}), "conv_id")), (String::new(), String::new()));
    }

    #[test]
    fn a_chat_file_names_the_chat_it_belongs_to() {
        assert_eq!(super::chat_of("projects/p/conversations/c-1/attachments/a.png").as_deref(), Some("c-1"));
        assert_eq!(super::chat_of("projects\\p\\conversations\\c-2\\shot.png").as_deref(), Some("c-2"));
        assert_eq!(super::chat_of("projects/p/folders.json"), None);
    }

    #[test]
    fn any_project_root_is_readable_by_its_full_path() {
        let dir = std::env::temp_dir().join(format!("ducky-roots-{}", std::process::id()));
        let (open, other) = (dir.join("Open"), dir.join("Open").join("Nested"));
        std::fs::create_dir_all(&other).unwrap();
        let roots = [open.as_path(), other.as_path()];
        assert_eq!(super::project_root_named(&other.to_string_lossy(), roots), Some(other.clone()));
        assert_eq!(super::project_root_named(&format!("{}/", open.to_string_lossy()), roots), Some(open.clone()));
        assert_eq!(super::project_root_named(&other.join("a.rs").to_string_lossy(), roots), None);
        assert_eq!(super::project_root_named("Nested", roots), None);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn pretty_json_has_no_space_after_a_colon() {
        let value = json!({"a": [1, {"b": "é"}], "c": {}});
        assert_eq!(super::tool_json(&value, false), r#"{"a":[1,{"b":"é"}],"c":{}}"#);
        assert_eq!(super::tool_json(&value, true), "{\n  \"a\":[\n    1,\n    {\n      \"b\":\"é\"\n    }\n  ],\n  \"c\":{}\n}");
    }

    #[test]
    fn arguments_are_coerced_as_pydantic_does() {
        let args = json!({"n": "12", "f": 3.0, "b": "true", "s": 5});
        assert_eq!(super::arg_int(&args, "n"), Ok(12));
        assert_eq!(super::arg_int(&args, "f"), Ok(3));
        assert_eq!(super::arg_int(&args, "missing"), Ok(0));
        assert!(super::arg_int(&json!({"n": "x"}), "n").is_err());
        assert!(super::arg_bool(&args, "b"));
        assert_eq!(super::arg_str(&args, "s"), "5");
    }

    #[test]
    fn a_chat_reaches_its_own_sandbox_and_no_other() {
        let mine = super::own_sandbox(&json!({"conv_id": "chat-1"})).expect("a chat's sandbox");
        assert_eq!(mine, crate::files::paths::sandboxes_root().join("chat-1"));
        for nobody in [json!({}), json!({"conv_id": " "}), json!({"conv_id": ".."}), json!({"conv_id": "../chat-2"})] {
            assert_eq!(super::own_sandbox(&nobody), None, "{nobody}");
        }
    }
}
