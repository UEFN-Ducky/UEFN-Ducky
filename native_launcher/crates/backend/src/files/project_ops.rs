//! The Content pane's file changes (`project_files.py`): new files and folders, rename,
//! move, copy, import from Explorer, delete to the undo trash and back, and saving a
//! dragged-in file where it is. Everything but a new folder and a dragged-in file goes
//! through the pipeline ([`Writer`]). Blocking: call from a blocking task.
//!
//! ponytail: on an island, a rename, move or delete of an entry holding Verse files
//! ([`VERSE_ENTRIES`]) or a delete of UEFN assets ([`UEFN_ASSETS`]) is refused so the
//! Python backend does it: it moves them through UEFN (VerseToolset, the listener) and
//! tidies revision control. They move here with the UEFN bridge.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use serde_json::{json, Map, Value};

use super::paths::{island_root, pyrepr, real_path, rel_from_root};
use super::writer::{Change, Ctx, Op, Writer};
use crate::api::file_kinds::{classify, classify_by_name, file_name, is_known_text_filename, stem_suffix};

pub const CONTENT_DIR: &str = "Content";
pub const ROOTS_PATH: &str = "__roots__";
pub const TEXT_OPEN_MAX_BYTES: usize = 8 * 1024 * 1024;
pub const TRASH_DIR_NAME: &str = ".undo-trash";
pub const DEFAULT_VERSE_FILE: &str = "using { /Verse.org/Simulation }\n\n";
pub const VERSE_ENTRIES: &str = "This entry holds Verse files: the UEFN bridge moves and deletes it.";
pub const UEFN_ASSETS: &str = "This entry holds UEFN assets: UEFN deletes it.";

/// One deleted entry Ctrl+Z can bring back. In memory, as in Python: a restart forgets
/// it, and [`Ops::purge_undo_trash`] clears what is left.
struct Trashed {
    orig: PathBuf,
    trash: PathBuf,
    rel: String,
}

static TRASH: LazyLock<Mutex<HashMap<String, Trashed>>> = LazyLock::new(Default::default);

type Answer = Result<Value, String>;

fn clean(rel: &str) -> String {
    rel.trim().replace('\\', "/").trim_matches('/').to_string()
}

fn starts(text: &str, prefix: &str) -> bool {
    text.trim().replace('\\', "/").get(..prefix.len()).is_some_and(|start| start.eq_ignore_ascii_case(prefix))
}

fn under(child: &Path, ancestor: &Path) -> bool {
    rel_from_root(child, ancestor).is_some()
}

/// The first 4 KB, to tell text from binary.
#[allow(clippy::disallowed_methods)]
fn head(path: &Path) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut bytes = Vec::new();
    fs::File::open(path).ok()?.take(4096).read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

fn is_text(path: &str, head: Option<&[u8]>) -> bool {
    classify(path, head)["kind"] == "text"
}

/// A file with one of these suffixes, or a folder with one anywhere under it (links
/// are not followed, as `os.walk` does not).
#[allow(clippy::disallowed_methods)]
fn holds(entry: &Path, suffixes: &[&str]) -> bool {
    let named = |path: &Path| path.extension().is_some_and(|ext| suffixes.contains(&format!(".{}", ext.to_string_lossy().to_lowercase()).as_str()));
    if entry.is_file() {
        return named(entry);
    }
    fs::read_dir(entry).into_iter().flatten().flatten().any(|child| match child.file_type() {
        Ok(kind) if kind.is_dir() => holds(&child.path(), suffixes),
        Ok(kind) if kind.is_file() => named(&child.path()),
        _ => false,
    })
}

/// `_dedupe_dest_name`: "name copy", "name copy 2", … keeping a file's extension.
fn dedupe(dest_parent: &Path, name: &str, is_dir: bool) -> String {
    if !dest_parent.join(name).exists() {
        return name.to_string();
    }
    let (stem, suffix) = if is_dir { (name, "") } else { stem_suffix(name) };
    let mut candidate = format!("{stem} copy{suffix}");
    let mut n = 1;
    while dest_parent.join(&candidate).exists() {
        n += 1;
        candidate = format!("{stem} copy {n}{suffix}");
    }
    candidate
}

fn decode_ext(encoded: &str) -> Result<PathBuf, String> {
    if !starts(encoded, "ext:") {
        return Err(format!("Not an external file path: {}", pyrepr(encoded)));
    }
    let part = &encoded.trim().replace('\\', "/")[4..];
    if part.is_empty() {
        return Err(format!("Empty external file path: {}", pyrepr(encoded)));
    }
    Ok(real_path(Path::new(part)))
}

fn posix(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn arg(args: &Map<String, Value>, name: &str) -> String {
    args.get(name).and_then(Value::as_str).unwrap_or_default().to_string()
}

/// The open project's file changes, made as `ctx` (None: the person).
pub struct Ops<'a> {
    writer: &'a Writer,
    root: PathBuf,
    folder: bool,
    ctx: Option<Ctx>,
}

impl<'a> Ops<'a> {
    /// `folder`: the open project is a plain folder, not an island.
    pub fn new(writer: &'a Writer, folder: bool, ctx: Option<Ctx>) -> Self {
        let root = if folder { real_path(&writer.root) } else { island_root(&writer.root) };
        Ops { writer, root, folder, ctx }
    }

    /// One panel method by its Python name and arguments.
    pub fn call(&self, method: &str, args: &Map<String, Value>) -> Answer {
        let a = |name: &str| arg(args, name);
        match method {
            "create_project_folder" => self.create_folder(&a("parent_relative"), &a("name")),
            "create_project_file" => self.create_file(&a("parent_relative"), &a("name"), &a("content"), false),
            "create_project_verse_file" => self.create_file(&a("parent_relative"), &a("name"), &a("content"), true),
            "rename_project_entry" => self.rename(&a("source_relative"), &a("new_name")),
            "move_project_entry" => self.relocate(&a("source_relative"), &a("dest_parent_relative"), false),
            "copy_project_entry" => self.relocate(&a("source_relative"), &a("dest_parent_relative"), true),
            "import_external_entries" => {
                let sources: Vec<String> = args.get("source_paths").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect();
                self.import(&a("dest_parent_relative"), &sources)
            }
            "delete_project_entry" => self.delete(&a("relative_path")),
            "restore_trashed_entry" => self.restore(&a("trash_token")),
            "write_external_file" => self.write_external(&a("encoded"), &a("content")),
            "write_project_file" => self.write_project_file(&a("relative_path"), &a("content")),
            other => Err(format!("no method {other}")),
        }
    }

    fn content_root_rel(&self) -> &'static str {
        if self.folder { "." } else { CONTENT_DIR }
    }

    fn rel_of(&self, full: &Path) -> String {
        rel_from_root(full, &self.root).unwrap_or_default()
    }

    /// `_abs_to_content_rel`: a full (or `abs:`) path inside the project, made relative.
    fn abs_to_rel(&self, rel: &str) -> Option<String> {
        let raw = if starts(rel, "abs:") { &rel.trim()[4..] } else { rel };
        Path::new(raw).is_absolute().then(|| rel_from_root(&real_path(Path::new(raw)), &self.root)).flatten()
    }

    /// `_is_workspace_locked_path`: outside the open project, so read-only here.
    fn locked(&self, rel: &str) -> bool {
        let mut rel = rel.trim().replace('\\', "/");
        if let Some(inside) = self.abs_to_rel(&rel) {
            rel = inside;
        }
        starts(&rel, "abs:") || starts(&rel, "ws:") || Path::new(&rel).is_absolute() || rel.is_empty() || rel.eq_ignore_ascii_case(ROOTS_PATH)
    }

    fn is_root_rel(&self, rel: &str) -> bool {
        let norm = clean(rel);
        let norm = self.abs_to_rel(&norm).unwrap_or(norm);
        norm.is_empty() || norm == "."
    }

    /// `_resolve_relative`: the full path, never outside the project.
    fn resolve(&self, rel: &str) -> Result<PathBuf, String> {
        let c = clean(rel);
        let target = if c.is_empty() { self.root.clone() } else { real_path(&self.root.join(&c)) };
        if !under(&target, &self.root) {
            return Err(format!("Path escapes project root: {}", pyrepr(rel)));
        }
        Ok(target)
    }

    /// `_require_writable_content_path`.
    fn writable(&self, rel: &str) -> Result<PathBuf, String> {
        if self.locked(rel) {
            return Err(format!("Outside the open project, so read-only here: {rel}. Open that project to change its files."));
        }
        self.resolve(rel)
    }

    /// `_require_writable_mutation`.
    fn mutation(&self, rel: &str) -> Result<PathBuf, String> {
        if self.is_root_rel(rel) {
            return Err("Cannot change the project folder itself.".into());
        }
        self.writable(rel)
    }

    fn entry(&self, rel: &str) -> Result<PathBuf, String> {
        let target = self.mutation(rel)?;
        if !target.exists() {
            return Err(format!("Not found: {rel}"));
        }
        Ok(target)
    }

    fn name(name: &str) -> Result<String, String> {
        let cleaned = name.trim().replace('\\', "/");
        if cleaned.is_empty() || cleaned.contains('/') || cleaned == "." || cleaned == ".." {
            return Err(format!("Invalid name: {}", pyrepr(name)));
        }
        Ok(cleaned)
    }

    fn join(&self, parent: &str, name: &str) -> Result<String, String> {
        let parent = clean(if parent.is_empty() { self.content_root_rel() } else { parent });
        let name = Self::name(name)?;
        Ok(if parent.is_empty() || parent == "." { name } else { format!("{parent}/{name}") })
    }

    fn dest_dir(&self, dest_parent: &str) -> Result<PathBuf, String> {
        let mut rel = clean(if dest_parent.is_empty() { self.content_root_rel() } else { dest_parent });
        if rel.is_empty() {
            rel = self.content_root_rel().into();
        }
        let dir = self.resolve(&rel)?;
        if !dir.is_dir() {
            return Err(format!("Not a directory: {dest_parent}"));
        }
        Ok(dir)
    }

    fn apply(&self, op: Op, full: &Path, tool: &str) -> Result<(), String> {
        let change = Change { op, path: full.to_string_lossy().into_owned(), tool: tool.into(), ctx: self.ctx.clone(), writer: Map::new() };
        self.writer.apply_now(change).map(drop).map_err(|err| err.to_string())
    }

    /// `is_editable_text_file`: a text file the panel may save.
    pub fn editable(&self, rel: &str) -> bool {
        let no_suffix = |path: &Path| stem_suffix(&path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()).1.is_empty();
        if starts(rel, "ext:") {
            if !is_text(rel, None) {
                return false;
            }
            return match decode_ext(rel) {
                Ok(target) if target.is_file() && no_suffix(&target) => head(&target).is_some_and(|bytes| is_text(rel, Some(&bytes))),
                _ => true,
            };
        }
        if self.locked(rel) || !is_text(rel, None) {
            return false;
        }
        if let Ok(target) = self.resolve(rel) {
            if target.is_file() && no_suffix(&target) {
                if let Some(bytes) = head(&target) {
                    return is_text(rel, Some(&bytes));
                }
            }
        }
        let name = file_name(rel);
        stem_suffix(&name).1.is_empty().then(|| is_known_text_filename(&name)).unwrap_or(true)
    }

    /// `create_project_folder`. ponytail: a folder is not a file, so it is made here and
    /// not journaled, as in Python.
    #[allow(clippy::disallowed_methods)]
    pub fn create_folder(&self, parent: &str, name: &str) -> Answer {
        self.writable(parent)?;
        let rel = self.join(parent, name)?;
        let target = self.resolve(&rel)?;
        if target.exists() {
            return Err(format!("Already exists: {rel}"));
        }
        fs::create_dir_all(&target).map_err(|err| err.to_string())?;
        Ok(json!({"path": self.rel_of(&target)}))
    }

    /// `create_project_file`, or `create_project_verse_file` when `verse`.
    pub fn create_file(&self, parent: &str, name: &str, content: &str, verse: bool) -> Answer {
        self.writable(parent)?;
        let mut safe = Self::name(name)?;
        if verse {
            if !safe.to_lowercase().ends_with(".verse") {
                safe.push_str(".verse");
            }
        } else {
            if stem_suffix(&safe).1.is_empty() {
                safe.push_str(".txt");
            }
            if classify_by_name(&safe).is_some_and(|kind| kind != "text") {
                return Err(format!("Cannot create binary file: {safe}"));
            }
        }
        let rel = self.join(parent, &safe)?;
        if !verse && !self.editable(&rel) {
            return Err(format!("Unsupported file type: {safe}"));
        }
        let target = self.resolve(&rel)?;
        if target.exists() {
            return Err(format!("Already exists: {rel}"));
        }
        let text = if verse && content.is_empty() { DEFAULT_VERSE_FILE } else { content };
        let tool = if verse { "create_project_verse_file" } else { "create_project_file" };
        self.apply(Op::Create { content: text.into() }, &target, tool)?;
        Ok(json!({"path": self.rel_of(&target)}))
    }

    /// Refused on an island when the entry holds Verse files; else whether to say `via`.
    fn verse_here(&self, entry: &Path) -> Result<bool, String> {
        let verse = holds(entry, &[".verse"]);
        if verse && !self.folder {
            return Err(VERSE_ENTRIES.into());
        }
        Ok(verse)
    }

    fn moved(&self, dest: &Path, verse: bool) -> Value {
        if verse { json!({"path": self.rel_of(dest), "via": "disk"}) } else { json!({"path": self.rel_of(dest)}) }
    }

    pub fn rename(&self, source_rel: &str, new_name: &str) -> Answer {
        self.mutation(source_rel)?;
        let safe = Self::name(new_name)?;
        let source = self.entry(source_rel)?;
        let dest = source.parent().unwrap_or(&self.root).join(&safe);
        if real_path(&dest) == source {
            return Ok(json!({"path": self.rel_of(&source)}));
        }
        if dest.exists() {
            return Err(format!("Already exists: {safe}"));
        }
        let verse = self.verse_here(&source)?;
        self.apply(Op::Rename { from: source.to_string_lossy().into_owned() }, &dest, "rename_project_entry")?;
        Ok(self.moved(&dest, verse))
    }

    /// `move_project_entry`, or `copy_project_entry` (renamed on a clash) when `copy`.
    pub fn relocate(&self, source_rel: &str, dest_parent: &str, copy: bool) -> Answer {
        self.mutation(source_rel)?;
        self.writable(dest_parent)?;
        let source = self.entry(source_rel)?;
        let dir = self.dest_dir(dest_parent)?;
        let is_dir = source.is_dir();
        if is_dir && under(&dir, &source) {
            let verb = if copy { "copy" } else { "move" };
            return Err(format!("Cannot {verb} a folder into itself or a descendant."));
        }
        let name = source.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let from = source.to_string_lossy().into_owned();
        if copy {
            let dest = dir.join(dedupe(&dir, &name, is_dir));
            self.apply(Op::Copy { from }, &dest, "copy_project_entry")?;
            return Ok(json!({"path": self.rel_of(&dest)}));
        }
        let dest = dir.join(&name);
        if real_path(&dest) == source {
            return Ok(json!({"path": self.rel_of(&source)}));
        }
        if dest.exists() {
            return Err(format!("Already exists at destination: {name}"));
        }
        let verse = self.verse_here(&source)?;
        self.apply(Op::Move { from }, &dest, "move_project_entry")?;
        Ok(self.moved(&dest, verse))
    }

    /// `import_external_entries`: a bad source is skipped and named in `errors`.
    pub fn import(&self, dest_parent: &str, sources: &[String]) -> Answer {
        self.writable(dest_parent)?;
        let dir = self.dest_dir(dest_parent)?;
        let (mut created, mut errors) = (Vec::new(), Vec::new());
        for raw in sources.iter().map(|s| s.trim()).filter(|s| !s.is_empty()) {
            let source = real_path(Path::new(raw));
            let Some(name) = source.file_name().map(|n| n.to_string_lossy().into_owned()) else {
                errors.push(format!("{raw}: not a file or folder"));
                continue;
            };
            if !source.exists() {
                errors.push(format!("{name}: not found"));
                continue;
            }
            let is_dir = source.is_dir();
            if is_dir && under(&dir, &source) {
                errors.push(format!("{name}: cannot copy a folder into itself"));
                continue;
            }
            let dest = dir.join(dedupe(&dir, &name, is_dir));
            match self.apply(Op::Import { from: source }, &dest, "import_external_entries") {
                Ok(()) => created.push(self.rel_of(&dest)),
                Err(err) => errors.push(format!("{name}: {err}")),
            }
        }
        Ok(json!({"paths": created, "errors": errors}))
    }

    /// `_trash_root`: beside Content on an island; app data for a folder, so a repo's
    /// `git status` never shows it.
    fn trash_root(&self) -> PathBuf {
        if self.folder {
            crate::app_data_dir().join("tmp").join("undo-trash").join(crate::api::project_paths::project_slug(&self.root.to_string_lossy()))
        } else {
            self.root.join(TRASH_DIR_NAME)
        }
    }

    /// `delete_project_entry`: into the undo trash, restorable with its token.
    pub fn delete(&self, rel: &str) -> Answer {
        let target = self.entry(rel)?;
        let verse = self.verse_here(&target)?;
        if !self.folder && holds(&target, &[".uasset", ".umap"]) {
            return Err(UEFN_ASSETS.into());
        }
        let name = target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let token = crate::api::uuid4().replace('-', "");
        let trash = self.trash_root().join(&token).join(&name);
        self.apply(Op::Delete { to_trash: Some(trash.clone()), trash_token: token.clone() }, &target, "delete_project_entry")?;
        let rel = clean(rel);
        TRASH.lock().unwrap_or_else(|e| e.into_inner()).insert(token.clone(), Trashed { orig: target, trash, rel: rel.clone() });
        let mut out = json!({"path": rel, "trash_token": token, "name": name});
        if verse {
            out["via"] = json!("disk");
        }
        Ok(out)
    }

    /// `restore_trashed_entry`: Ctrl+Z of a delete.
    pub fn restore(&self, token: &str) -> Answer {
        let mut trashed = TRASH.lock().unwrap_or_else(|e| e.into_inner());
        let Some(meta) = trashed.get(token) else { return Err("Nothing to restore — already restored or expired.".into()) };
        if !meta.trash.exists() {
            trashed.remove(token);
            return Err("Trashed item is no longer available.".into());
        }
        let parent = meta.orig.parent().map(Path::to_path_buf).unwrap_or_default();
        let name = meta.orig.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let dest = if meta.orig.exists() { parent.join(dedupe(&parent, &name, meta.trash.is_dir())) } else { meta.orig.clone() };
        let rel = rel_from_root(&dest, &self.root).unwrap_or_else(|| meta.rel.clone());
        self.apply(Op::Restore { from: meta.trash.clone() }, &dest, "restore_trashed_entry")?;
        if let Some(slot) = meta.trash.parent() {
            Writer::remove_scratch(slot); // the now-empty token folder
        }
        trashed.remove(token);
        Ok(json!({"path": rel}))
    }

    /// `purge_undo_trash`: at startup nothing in the trash can be restored any more.
    pub fn purge_undo_trash(&self) {
        TRASH.lock().unwrap_or_else(|e| e.into_inner()).clear();
        Writer::remove_scratch(&self.trash_root());
    }

    /// `write_project_file`: the editor's save; an `ext:` file is saved where it is.
    pub fn write_project_file(&self, rel: &str, content: &str) -> Answer {
        if starts(rel, "ext:") { self.write_external(rel, content) } else { self.save(rel, content) }
    }

    /// `verse_editor.io.write_file`: the panel's rules, then one pipeline write. The
    /// `mtime_ns` / `size` let the editor's watcher know its own save.
    /// ponytail: the follow-code diff's content cache stays the caller's to seed.
    pub fn save(&self, rel: &str, content: &str) -> Answer {
        let target = self.writable(rel)?;
        if !self.editable(rel) {
            return Err(format!("File type cannot be saved in panel: {rel}"));
        }
        let change = Change { op: Op::Write { content: content.into(), expected_hash: None }, path: target.to_string_lossy().into_owned(), tool: "panel_save".into(), ctx: self.ctx.clone(), writer: Map::new() };
        let done = self.writer.apply_now(change).map_err(|err| err.to_string())?;
        let mut out = json!({"path": self.rel_of(&target), "bytes_written": done.bytes_written});
        if let Ok(meta) = target.metadata() {
            let ns = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos() as u64);
            out["mtime_ns"] = json!(ns);
            out["size"] = json!(meta.len());
        }
        Ok(out)
    }

    /// `write_external_file`: a file the person dragged in (`ext:`), saved where it is.
    /// The drop is the permission; it is not a project file, so nothing is journaled.
    pub fn write_external(&self, encoded: &str, content: &str) -> Answer {
        let target = decode_ext(encoded)?;
        if !target.parent().is_some_and(Path::is_dir) {
            return Err(format!("Folder no longer exists: {encoded}"));
        }
        let refused = || format!("File type cannot be saved in panel: {encoded}");
        if target.is_file() && head(&target).is_some_and(|bytes| !is_text(encoded, Some(&bytes))) {
            return Err(refused());
        }
        if !self.editable(encoded) {
            return Err(refused());
        }
        if content.len() > TEXT_OPEN_MAX_BYTES {
            return Err("File is too large to save from the panel.".into());
        }
        self.writer.write_outside(&target, content).map_err(|err| err.to_string())?;
        Ok(json!({"path": format!("ext:{}", posix(&target))}))
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;

    fn island(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("ducky-ops-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("Content/Verse")).unwrap();
        fs::write(root.join(format!("{name}.uefnproject")), "{}").unwrap();
        real_path(&root)
    }

    fn writer(root: &Path) -> Writer {
        Writer { locks_dir: root.with_extension("locks"), ..Writer::for_root(root) }
    }

    #[test]
    fn create_rename_copy_move_delete_and_restore() {
        let root = island("flow");
        let w = writer(&root);
        let ops = Ops::new(&w, false, None);
        assert_eq!(ops.create_folder("Content", "Data").unwrap()["path"], "Content/Data");
        assert_eq!(ops.create_file("Content/Data", "notes", "hi", false).unwrap()["path"], "Content/Data/notes.txt");
        assert_eq!(ops.create_file("Content/Data", "pic.png", "", false).unwrap_err(), "Cannot create binary file: pic.png");
        assert_eq!(ops.create_file("Content/Data", "notes.txt", "", false).unwrap_err(), "Already exists: Content/Data/notes.txt");
        assert_eq!(ops.copy_or_err("Content/Data/notes.txt", "Content/Data"), "Content/Data/notes copy.txt");
        assert_eq!(ops.rename("Content/Data/notes copy.txt", "b.txt").unwrap()["path"], "Content/Data/b.txt");
        assert_eq!(ops.relocate("Content/Data/b.txt", "Content", false).unwrap()["path"], "Content/b.txt");
        assert_eq!(ops.relocate("Content/Data", "Content/Data", false).unwrap_err(), "Cannot move a folder into itself or a descendant.");
        let gone = ops.delete("Content/b.txt").unwrap();
        assert!(!root.join("Content/b.txt").exists());
        assert_eq!(ops.restore(gone["trash_token"].as_str().unwrap()).unwrap()["path"], "Content/b.txt");
        assert_eq!(fs::read_to_string(root.join("Content/b.txt")).unwrap(), "hi");
        assert!(ops.restore(gone["trash_token"].as_str().unwrap()).is_err());
        assert_eq!(ops.delete("/").unwrap_err(), "Cannot change the project folder itself.");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn verse_and_assets_stay_with_uefn_and_outside_paths_are_read_only() {
        let root = island("verse");
        let w = writer(&root);
        let ops = Ops::new(&w, false, None);
        fs::write(root.join("Content/Verse/a.verse"), "x").unwrap();
        fs::write(root.join("Content/Map.umap"), "x").unwrap();
        assert_eq!(ops.rename("Content/Verse", "Code").unwrap_err(), VERSE_ENTRIES);
        assert_eq!(ops.delete("Content/Map.umap").unwrap_err(), UEFN_ASSETS);
        assert!(ops.create_folder("abs:C:/Elsewhere", "x").unwrap_err().starts_with("Outside the open project"));
        assert_eq!(ops.create_file("Content", "../../x", "", false).unwrap_err(), "Invalid name: '../../x'");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn the_editors_save_goes_through_the_pipeline_with_its_stamp() {
        let root = island("save");
        let w = writer(&root);
        let ops = Ops::new(&w, false, None);
        let saved = ops.write_project_file("Content/Verse/a.verse", "x := 1\n").unwrap();
        assert_eq!((saved["path"].as_str(), saved["bytes_written"].as_u64(), saved["size"].as_u64()), (Some("Content/Verse/a.verse"), Some(7), Some(7)));
        assert!(saved["mtime_ns"].as_u64().unwrap() > 0);
        assert_eq!(ops.save("Content/p.png", "x").unwrap_err(), "File type cannot be saved in panel: Content/p.png");
        assert!(ops.save("abs:C:/Elsewhere/a.txt", "x").unwrap_err().starts_with("Outside the open project"));
        let _ = fs::remove_dir_all(&root);
    }

    impl Ops<'_> {
        fn copy_or_err(&self, source: &str, dest: &str) -> String {
            self.relocate(source, dest, true).map_or_else(|err| err, |ok| ok["path"].as_str().unwrap_or_default().to_string())
        }
    }
}
