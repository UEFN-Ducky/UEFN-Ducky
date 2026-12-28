//! The Content pane's file changes (`project_files.py`): new files and folders, rename,
//! move, copy, import from Explorer, delete to the undo trash and back, and saving a
//! dragged-in file where it is. Everything but a new folder and a dragged-in file goes
//! through the pipeline ([`Writer`]). Blocking: call from a blocking task.
//!
//! Verse entries move and go through UEFN in the pipeline ([`super::editor`]); their
//! answers say `via` and Lore drops the pending adds left behind, after the answer
//! ([`editor::drop_lore_orphans_with`]). On an island, UEFN
//! assets (`.uasset` / `.umap`) are deleted through the listener first.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use serde_json::{json, Map, Value};

use super::editor;
use super::paths::{island_root, pyrepr, real_path, rel_from_root};
use super::writer::{Change, Ctx, Op, WriteResult, Writer};
use crate::api::file_kinds::{classify, classify_by_name, file_name, is_known_text_filename, stem_suffix};
use crate::bridge::import_check;

pub const CONTENT_DIR: &str = "Content";
pub const ROOTS_PATH: &str = "__roots__";
pub const TEXT_OPEN_MAX_BYTES: usize = 8 * 1024 * 1024;
pub const TRASH_DIR_NAME: &str = ".undo-trash";
/// A folder's undo trash at the top of its own drive, when app data is on another one.
pub const DRIVE_TRASH_DIR_NAME: &str = ".ducky-undo-trash";
pub const DEFAULT_VERSE_FILE: &str = "using { /Verse.org/Simulation }\n\n";

/// One deleted entry Ctrl+Z can bring back. In memory, as in Python: a restart forgets
/// it, and [`purge_stale_trash`] clears what is left.
struct Trashed {
    orig: PathBuf,
    trash: PathBuf,
    rel: String,
}

static TRASH: LazyLock<Mutex<HashMap<String, Trashed>>> = LazyLock::new(Default::default);

type Answer = Result<Value, String>;

/// `purge_undo_trash`, for every project: a trashed entry no token of this run restores
/// can never come back (the tokens of an earlier run went with it), so it goes. The folder
/// projects' trash is under `data_dir` or at the top of their own drive ([`drive_trashes`]),
/// an island's beside its Content; `opened` are the projects Ducky has opened. An entry
/// deleted in this run stays. How many went. Blocking.
#[allow(clippy::disallowed_methods)]
pub fn purge_stale_trash(data_dir: &Path, opened: &[String]) -> usize {
    let mut trashes = vec![data_dir.join("tmp").join("undo-trash")];
    let islands = opened.iter().map(|path| island_root(Path::new(path))).filter(|island| crate::api::project_paths::has_uefnproject(island));
    trashes.extend(islands.map(|island| island.join(TRASH_DIR_NAME)));
    let on_drives = drive_trashes(data_dir, opened);
    trashes.extend(on_drives.iter().cloned());
    let live: Vec<PathBuf> = TRASH.lock().unwrap_or_else(|e| e.into_inner()).values().map(|kept| kept.trash.clone()).collect();
    let mut removed = 0;
    // A trash holds one folder per delete (its token); the folder projects' has one level more.
    let mut slots: Vec<PathBuf> = Vec::new();
    for (index, trash) in trashes.iter().enumerate() {
        for entry in std::fs::read_dir(trash).into_iter().flatten().flatten() {
            if index == 0 {
                slots.extend(std::fs::read_dir(entry.path()).into_iter().flatten().flatten().map(|slot| slot.path()));
            } else {
                slots.push(entry.path());
            }
        }
    }
    let in_use = |slot: &Path| {
        let slot = real_path(slot);
        live.iter().any(|kept| real_path(kept).starts_with(&slot))
    };
    for slot in slots.into_iter().filter(|slot| !in_use(slot)) {
        Writer::remove_scratch(&slot);
        removed += usize::from(!slot.exists());
    }
    // The folders left empty go too (a non-empty one holds this run's deletes).
    for trash in &trashes {
        for project in std::fs::read_dir(trash).into_iter().flatten().flatten() {
            Writer::remove_empty_scratch(&project.path());
        }
        Writer::remove_empty_scratch(trash);
    }
    // The drive's own folder once no project of it (another person's either) is left in it.
    for top in on_drives.iter().filter_map(|trash| trash.parent()) {
        Writer::remove_empty_scratch(top);
    }
    removed
}

/// The undo trash of each opened folder project that lies on another drive than app data:
/// its own folder there only, for a drive can hold another person's too.
fn drive_trashes(data_dir: &Path, opened: &[String]) -> Vec<PathBuf> {
    let of = |path: &String| Some(drive_trash(Path::new(path), data_dir)?.join(crate::api::project_paths::project_slug(path)));
    let mut found: Vec<PathBuf> = Vec::new();
    for trash in opened.iter().filter_map(of) {
        if !found.contains(&trash) {
            found.push(trash);
        }
    }
    found
}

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
    let target = real_path(Path::new(part));
    if !crate::files::paths::outside_allowed(&target) {
        return Err(format!("{}: {}", crate::files::paths::OUTSIDE_NOT_OPENED, pyrepr(encoded)));
    }
    Ok(target)
}

/// `<drive>:\.ducky-undo-trash` when `root` is on another drive than `app_trash`; None
/// when they share one or either is not on a drive letter (it is then app data's).
fn drive_trash(root: &Path, app_trash: &Path) -> Option<PathBuf> {
    use std::path::{Component, Prefix};
    let letter = |path: &Path| match path.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => Some(letter.to_ascii_uppercase()),
            _ => None,
        },
        _ => None,
    };
    let (here, there) = (letter(root)?, letter(app_trash)?);
    (here != there).then(|| PathBuf::from(format!("{}:\\", here as char)).join(DRIVE_TRASH_DIR_NAME))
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
    /// Who the journal credits; empty = taken from `ctx`.
    meta: Map<String, Value>,
    /// The Lore changelist the clean-up after a Verse move or delete drops from; None is Lore's library.
    lore: Option<editor::Lore>,
}

impl<'a> Ops<'a> {
    /// `folder`: the open project is a plain folder, not an island.
    pub fn new(writer: &'a Writer, folder: bool, ctx: Option<Ctx>) -> Self {
        let root = if folder { real_path(&writer.root) } else { island_root(&writer.root) };
        Ops { writer, root, folder, ctx, meta: Map::new(), lore: None }
    }

    /// Changes in another folder the writer reaches (another project, a chat's own sandbox),
    /// as a plain folder.
    pub fn at(writer: &'a Writer, root: &Path, ctx: Option<Ctx>) -> Self {
        Ops { writer, root: real_path(root), folder: true, ctx, meta: Map::new(), lore: None }
    }

    /// Changes credited as `meta` (`identity.current_writer`).
    pub fn with_meta(mut self, meta: Map<String, Value>) -> Self {
        self.meta = meta;
        self
    }

    /// A full path as this project's relative one, None outside it.
    pub fn rel_in(&self, full: &Path) -> Option<String> {
        rel_from_root(&real_path(full), &self.root)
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
            "delete_project_entry" => self.panel_delete(&a("relative_path")),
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

    fn apply(&self, op: Op, full: &Path, tool: &str) -> Result<WriteResult, String> {
        let change = Change { op, path: full.to_string_lossy().into_owned(), tool: tool.into(), ctx: self.ctx.clone(), writer: self.meta.clone() };
        self.writer.apply_now(change).map_err(|err| err.to_string())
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
        if stem_suffix(&name).1.is_empty() { is_known_text_filename(&name) } else { true }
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

    /// The answer of a path op: `via`, and Lore's tidy-up queued (it runs after the answer)
    /// when it moved Verse files away from `gone`.
    fn moved(&self, mut out: Value, done: &WriteResult, gone: &str) -> Value {
        if !done.via.is_empty() {
            editor::drop_lore_orphans_with(&self.root, &[gone.to_string()], self.lore.clone());
            out["via"] = json!(done.via);
        }
        out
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
        let done = self.apply(Op::Rename { from: source.to_string_lossy().into_owned() }, &dest, "rename_project_entry")?;
        Ok(self.moved(json!({"path": self.rel_of(&dest)}), &done, &clean(source_rel)))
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
        let done = self.apply(Op::Move { from }, &dest, "move_project_entry")?;
        Ok(self.moved(json!({"path": self.rel_of(&dest)}), &done, &clean(source_rel)))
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
            // UEFN imports a model dropped into its Content folder: a broken one stays out.
            if !self.folder && !is_dir && import_check::is_model(&source) {
                if let Err(why) = import_check::check(&source) {
                    errors.push(why);
                    continue;
                }
            }
            let dest = dir.join(dedupe(&dir, &name, is_dir));
            match self.apply(Op::Import { from: source }, &dest, "import_external_entries") {
                Ok(_) => created.push(self.rel_of(&dest)),
                Err(err) => errors.push(format!("{name}: {err}")),
            }
        }
        Ok(json!({"paths": created, "errors": errors}))
    }

    /// `_trash_root`: beside Content on an island; app data for a folder, so a repo's
    /// `git status` never shows it. A folder on another drive than app data keeps it at the
    /// top of its own drive, so a delete is a quick rename, never a copy of the whole folder.
    fn trash_root(&self) -> PathBuf {
        if !self.folder {
            return self.root.join(TRASH_DIR_NAME);
        }
        let slug = crate::api::project_paths::project_slug(&self.root.to_string_lossy());
        let in_app = crate::app_data_dir().join("tmp").join("undo-trash").join(&slug);
        match drive_trash(&self.root, &in_app) {
            Some(top) => {
                let made = Writer::scratch_dir_or(&top.join(&slug), in_app);
                Writer::hide_scratch(&top);
                made
            }
            None => in_app,
        }
    }

    /// The panel's `delete_project_entry`: on an island, UEFN assets go through UEFN first
    /// (a disk-only delete leaves them in the Content Browser); what is left is trashed.
    pub fn panel_delete(&self, rel: &str) -> Answer {
        let target = self.entry(rel)?;
        if !self.folder && holds(&target, &[".uasset", ".umap"]) {
            editor::delete_assets(self.writer.editor.as_deref(), &self.rel_of(&target))?;
            if !target.exists() {
                let name = target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                return Ok(json!({"path": clean(rel), "name": name}));
            }
        }
        self.delete(rel)
    }

    /// `delete_project_entry`: into the undo trash, restorable with its token.
    pub fn delete(&self, rel: &str) -> Answer {
        let target = self.entry(rel)?;
        let name = target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let rel = clean(rel);
        let token = crate::api::uuid4().replace('-', "");
        let trash = self.trash_root().join(&token).join(&name);
        let done = self.apply(Op::Delete { to_trash: Some(trash.clone()), trash_token: token.clone() }, &target, "delete_project_entry")?;
        TRASH.lock().unwrap_or_else(|e| e.into_inner()).insert(token.clone(), Trashed { orig: target, trash, rel: rel.clone() });
        Ok(self.moved(json!({"path": rel, "trash_token": token, "name": name}), &done, &rel))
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

    /// `write_project_file`: the editor's save; an `ext:` file is saved where it is.
    pub fn write_project_file(&self, rel: &str, content: &str) -> Answer {
        if starts(rel, "ext:") { self.write_external(rel, content) } else { self.save(rel, content) }
    }

    /// `verse_editor.io.write_file`: the panel's rules, then one pipeline write (which
    /// seeds the follow-code cache). The `mtime_ns` / `size` let the editor's watcher
    /// know its own save.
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
    fn a_purge_drops_an_earlier_runs_trash_and_keeps_what_this_run_can_restore() {
        let root = island("purge");
        fs::write(root.join("Content/b.txt"), "hi").unwrap();
        let w = writer(&root);
        let ops = Ops::new(&w, false, None);
        // Left by a run before this one: no token restores it.
        let stale = root.join(TRASH_DIR_NAME).join("an-earlier-run").join("old.txt");
        fs::create_dir_all(stale.parent().unwrap()).unwrap();
        fs::write(&stale, "old").unwrap();
        let gone = ops.delete("Content/b.txt").unwrap();
        let (data, opened) = (root.with_extension("data"), [root.to_string_lossy().into_owned()]);
        assert_eq!(purge_stale_trash(&data, &opened), 1);
        assert!(!stale.exists() && root.join(TRASH_DIR_NAME).is_dir(), "this run's delete stays");
        assert_eq!(ops.restore(gone["trash_token"].as_str().unwrap()).unwrap()["path"], "Content/b.txt");
        assert_eq!(fs::read_to_string(root.join("Content/b.txt")).unwrap(), "hi");
        // Nothing is left to keep: the empty trash goes, and a folder that is no island's is never looked at.
        fs::remove_file(root.join("purge.uefnproject")).unwrap();
        fs::create_dir_all(root.join(TRASH_DIR_NAME).join("theirs")).unwrap();
        assert_eq!(purge_stale_trash(&data, &opened), 0);
        assert!(root.join(TRASH_DIR_NAME).join("theirs").is_dir());
        fs::write(root.join("purge.uefnproject"), "{}").unwrap();
        assert_eq!(purge_stale_trash(&data, &opened), 1);
        assert!(!root.join(TRASH_DIR_NAME).exists());
        let _ = fs::remove_dir_all(&root);
    }

    /// UEFN watches its Content folder: a file shows up there whole, and a broken model never.
    #[test]
    fn a_dropped_file_arrives_whole_and_a_broken_model_stays_out() {
        const BIG: usize = 64 << 20;
        let (root, other, outside) = (island("drop"), island("dropfolder"), island("dropsource"));
        fs::write(outside.join("half.fbx"), "; FBX 7.4.0 project file\nObjects:  {\n").unwrap();
        fs::write(outside.join("note.txt"), "").unwrap();
        fs::write(outside.join("big.wav"), vec![7u8; BIG]).unwrap();
        fs::create_dir_all(outside.join("set/deep")).unwrap();
        fs::write(outside.join("set/deep/paint.png"), "p").unwrap();
        let sources: Vec<String> = ["half.fbx", "note.txt", "set", "big.wav"].iter().map(|n| outside.join(n).to_string_lossy().into_owned()).collect();
        let arriving = root.join("Content/big.wav");
        let first_seen = std::thread::spawn(move || {
            let until = Instant::now() + Duration::from_secs(60);
            while Instant::now() < until {
                if let Ok(meta) = fs::metadata(&arriving) {
                    return meta.len() as usize;
                }
            }
            0
        });
        let w = writer(&root);
        let done = Ops::new(&w, false, None).import("Content", &sources).unwrap();
        assert_eq!(done["paths"], json!(["Content/note.txt", "Content/set", "Content/big.wav"]));
        assert_eq!(done["errors"], json!(["half.fbx is cut off: its end is missing. Export or download it again."]));
        assert_eq!(first_seen.join().unwrap(), BIG, "never seen half copied");
        assert_eq!(fs::read_to_string(root.join("Content/set/deep/paint.png")).unwrap(), "p");
        let names = |dir: &Path| fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).filter(|n| n.ends_with(".tmp")).count();
        assert_eq!(names(&root.join("Content")) + names(&root.join("Content/set/deep")), 0, "no temp file is left");
        // Any other folder takes any file.
        let w = Writer { other_roots: vec![other.clone()], ..writer(&root) };
        let done = Ops::at(&w, &other, None).import("Content", &sources[..1]).unwrap();
        assert_eq!((&done["paths"], &done["errors"]), (&json!(["Content/half.fbx"]), &json!([])));
        for dir in [&root, &other, &outside] {
            let _ = fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn another_folder_deletes_into_the_undo_trash_and_restores() {
        let (root, other) = (island("open"), island("other"));
        fs::write(other.join("probe.txt"), "x").unwrap();
        // As `Access` builds it: another project or the chat's sandbox is one of its other roots.
        let w = Writer { other_roots: vec![other.clone()], ..writer(&root) };
        let ops = Ops::at(&w, &other, None);
        let gone = ops.delete("probe.txt").unwrap();
        assert_eq!(gone["path"], "probe.txt");
        assert!(!other.join("probe.txt").exists());
        assert_eq!(ops.restore(gone["trash_token"].as_str().unwrap()).unwrap()["path"], "probe.txt");
        assert_eq!(fs::read_to_string(other.join("probe.txt")).unwrap(), "x");
        assert_eq!(ops.delete(".").unwrap_err(), "Cannot change the project folder itself.");
        let _ = fs::remove_dir_all(ops.trash_root());
        for dir in [&root, &other] {
            let _ = fs::remove_dir_all(dir);
        }
    }

    use crate::files::editor::tests::StandIn;
    use crate::files::editor::UEFN_OFFLINE;
    use crate::verse_editor::lore_host::Backend;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{mpsc, Arc};
    use std::time::{Duration, Instant};

    fn probe(root: &Path) {
        fs::create_dir_all(root.join("Content/Verse/Probe/Sub")).unwrap();
        fs::write(root.join("Content/Verse/Probe/a.verse"), "a").unwrap();
        fs::write(root.join("Content/Verse/Probe/Sub/b.verse"), "b").unwrap();
    }

    fn open_on(root: &Path) -> Arc<StandIn> {
        Arc::new(StandIn { island: root.to_string_lossy().into(), package: "/Isle".into(), root: root.to_path_buf(), content_root: "/Isle".into(), ..StandIn::default() })
    }

    #[test]
    fn verse_entries_go_through_uefn_when_it_has_the_island_open() {
        let root = island("verse");
        probe(&root);
        let ed = open_on(&root);
        let w = Writer { editor: Some(ed.clone()), ..writer(&root) };
        let ops = Ops::new(&w, false, None);
        assert_eq!(ops.rename("Content/Verse/Probe/a.verse", "c.verse").unwrap(), json!({"path": "Content/Verse/Probe/c.verse", "via": "uefn"}));
        assert_eq!(ops.rename("Content/Verse/Probe", "Renamed").unwrap()["via"], "uefn");
        assert!(root.join("Content/Verse/Renamed/Sub/b.verse").is_file());
        // Verse to another type is a disk rename; the toolset only takes .verse names.
        assert_eq!(ops.rename("Content/Verse/Renamed/c.verse", "c.txt").unwrap(), json!({"path": "Content/Verse/Renamed/c.txt", "via": "disk"}));
        let calls = ed.calls.lock().unwrap().iter().filter(|c| !c.starts_with("ListFiles")).cloned().collect::<Vec<_>>();
        assert_eq!(calls, [r#"Move {"sourcePath":"/Isle/Verse/Probe/a.verse","destinationPath":"/Isle/Verse/Probe/c.verse"}"#, r#"Move {"sourcePath":"/Isle/Verse/Probe","destinationPath":"/Isle/Verse/Renamed"}"#]);
        // Delete: a .verse-only folder goes through UEFN, the trash keeps the undo copy.
        fs::remove_file(root.join("Content/Verse/Renamed/c.txt")).unwrap();
        let gone = ops.delete("Content/Verse/Renamed").unwrap();
        assert_eq!(gone["via"], "uefn");
        assert!(!root.join("Content/Verse/Renamed").exists());
        assert!(root.join(TRASH_DIR_NAME).join(gone["trash_token"].as_str().unwrap()).join("Renamed/Sub/b.verse").is_file());
        assert_eq!(ops.restore(gone["trash_token"].as_str().unwrap()).unwrap()["path"], "Content/Verse/Renamed");
        assert!(root.join("Content/Verse/Renamed/Sub/b.verse").is_file());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn with_uefn_closed_verse_folders_move_file_by_file() {
        let root = island("closed");
        probe(&root);
        let w = writer(&root);
        let ops = Ops::new(&w, false, None);
        fs::create_dir_all(root.join("Content/Verse/Other")).unwrap();
        assert_eq!(ops.relocate("Content/Verse/Probe", "Content/Verse/Other", false).unwrap(), json!({"path": "Content/Verse/Other/Probe", "via": "disk"}));
        assert!(root.join("Content/Verse/Other/Probe/Sub/b.verse").is_file() && !root.join("Content/Verse/Probe").exists());
        let gone = ops.delete("Content/Verse/Other/Probe").unwrap();
        assert_eq!(gone["via"], "disk");
        assert!(!root.join("Content/Verse/Other/Probe").exists());
        fs::write(root.join("Content/notes.md"), "x").unwrap();
        assert!(ops.delete("Content/notes.md").unwrap().get("via").is_none());
        assert!(ops.create_folder("abs:C:/Elsewhere", "x").unwrap_err().starts_with("Outside the open project"));
        assert_eq!(ops.create_file("Content", "../../x", "", false).unwrap_err(), "Invalid name: '../../x'");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn uefn_stopping_partway_is_an_error_and_moves_nothing_more() {
        let root = island("partway");
        probe(&root);
        let ed = Arc::new(StandIn { partway: true, ..Arc::into_inner(open_on(&root)).unwrap() });
        let w = Writer { editor: Some(ed), ..writer(&root) };
        let err = Ops::new(&w, false, None).rename("Content/Verse/Probe/a.verse", "c.verse").unwrap_err();
        assert!(err.starts_with("UEFN stopped partway moving a.verse: both "), "{err}");
        assert!(root.join("Content/Verse/Probe/a.verse").is_file() && root.join("Content/Verse/Probe/c.verse").is_file());
        let _ = fs::remove_dir_all(&root);
    }

    /// A source control that never answers until the test lets it go.
    struct Stuck {
        calls: AtomicUsize,
        gate: Mutex<mpsc::Receiver<()>>,
    }

    impl Backend for Stuck {
        fn status(&self, _root: &str) -> Result<Value, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let _ = self.gate.lock().unwrap().recv();
            Err("let go".into())
        }

        fn drop_paths(&self, _root: &str, paths: &[String]) -> Result<Value, String> {
            Ok(json!({"ok": true, "dropped": paths}))
        }

        fn revert_local(&self, _root: &str) -> Result<Value, String> {
            Ok(json!({"ok": true}))
        }
    }

    #[test]
    fn a_source_control_that_never_answers_holds_up_no_delete() {
        let root = island("stuck");
        fs::create_dir_all(root.join(".lore")).unwrap();
        probe(&root);
        fs::write(root.join("Content/Verse/Probe/c.verse"), "c").unwrap();
        let (let_go, gate) = mpsc::channel::<()>();
        let lore = Arc::new(Stuck { calls: AtomicUsize::new(0), gate: Mutex::new(gate) });
        let w = writer(&root);
        let ops = Ops { lore: Some(lore.clone() as editor::Lore), ..Ops::new(&w, false, None) };
        let started = Instant::now();
        let gone = ops.delete("Content/Verse/Probe/a.verse").unwrap();
        assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
        assert_eq!(gone["via"], "disk");
        assert!(!root.join("Content/Verse/Probe/a.verse").exists());
        assert!(root.join(TRASH_DIR_NAME).join(gone["trash_token"].as_str().unwrap()).join("a.verse").is_file());
        while lore.calls.load(Ordering::SeqCst) == 0 {
            assert!(started.elapsed() < Duration::from_secs(5), "the clean-up never started");
            std::thread::sleep(Duration::from_millis(5));
        }
        // Two more while the first clean-up hangs: they answer too, and share the next one.
        let more = Instant::now();
        ops.delete("Content/Verse/Probe/Sub/b.verse").unwrap();
        ops.delete("Content/Verse/Probe/c.verse").unwrap();
        assert!(more.elapsed() < Duration::from_secs(2), "{:?}", more.elapsed());
        // A Check-In waits for it.
        assert!(!editor::wait_lore_tidy(&root, Duration::from_millis(100)));
        drop(let_go);
        assert!(editor::wait_lore_tidy(&root, Duration::from_secs(5)));
        assert_eq!(lore.calls.load(Ordering::SeqCst), 2);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_start_empties_only_its_own_projects_trash_on_another_drive() {
        let data = Path::new(r"C:\Users\me\AppData\Local\UEFN-Ducky");
        let opened = [r"D:\Work\Repo", r"C:\Work\Here", r"D:\Work\Repo", r"E:\Other"].map(String::from);
        let found = drive_trashes(data, &opened);
        if cfg!(windows) {
            let slug = |path: &str| crate::api::project_paths::project_slug(path);
            let at = |drive: &str, path: &str| PathBuf::from(format!("{drive}:\\")).join(DRIVE_TRASH_DIR_NAME).join(slug(path));
            assert_eq!(found, [at("D", r"D:\Work\Repo"), at("E", r"E:\Other")], "one folder per project, never the whole drive's");
        } else {
            assert!(found.is_empty());
        }
    }

    #[test]
    fn a_folder_keeps_its_undo_trash_on_its_own_drive() {
        let app = Path::new(r"C:\Users\me\AppData\Local\UEFN-Ducky\tmp\undo-trash\repo");
        if cfg!(windows) {
            assert_eq!(drive_trash(Path::new(r"D:\Work\Repo"), app), Some(PathBuf::from(r"D:\.ducky-undo-trash")));
            assert_eq!(drive_trash(Path::new(r"\\?\d:\Work\Repo"), app), Some(PathBuf::from(r"D:\.ducky-undo-trash")));
            assert_eq!(drive_trash(Path::new(r"\\?\C:\Work\Repo"), app), None);
            assert_eq!(drive_trash(Path::new(r"\\server\share\Repo"), app), None);
        }
        assert_eq!(drive_trash(Path::new("/home/me/repo"), Path::new("/home/me/.local/undo-trash")), None);
    }

    #[cfg(windows)]
    #[test]
    fn a_folder_with_a_file_in_use_is_left_as_it_was_and_named() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = island("busy");
        fs::create_dir_all(root.join("Content/Data/Deep")).unwrap();
        fs::write(root.join("Content/Data/a.txt"), "a").unwrap();
        fs::write(root.join("Content/Data/Deep/held.txt"), "h").unwrap();
        let w = writer(&root);
        let ops = Ops::new(&w, false, None);
        let held = fs::OpenOptions::new().read(true).share_mode(0).open(root.join("Content/Data/Deep/held.txt")).unwrap();
        let started = Instant::now();
        let err = ops.delete("Content/Data").unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
        assert!(err.contains("held.txt is in use by another program, so Data was left as it was"), "{err}");
        assert!(root.join("Content/Data/a.txt").is_file() && root.join("Content/Data/Deep/held.txt").is_file());
        assert!(fs::read_dir(root.join(TRASH_DIR_NAME)).unwrap().next().is_none(), "nothing is left in the trash");
        // Closed, the same delete goes to the trash and Ctrl+Z brings it back whole.
        drop(held);
        let gone = ops.delete("Content/Data").unwrap();
        assert!(!root.join("Content/Data").exists());
        assert_eq!(ops.restore(gone["trash_token"].as_str().unwrap()).unwrap()["path"], "Content/Data");
        assert_eq!(fs::read_to_string(root.join("Content/Data/Deep/held.txt")).unwrap(), "h");
        assert!(root.join("Content/Data/a.txt").is_file());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn island_assets_are_deleted_through_the_listener() {
        let root = island("assets");
        fs::write(root.join("Content/Map.umap"), "x").unwrap();
        fs::create_dir_all(root.join("Content/Meshes")).unwrap();
        fs::write(root.join("Content/Meshes/Rock.uasset"), "x").unwrap();
        assert_eq!(Ops::new(&writer(&root), false, None).panel_delete("Content/Map.umap").unwrap_err(), UEFN_OFFLINE);
        let offline = Writer { editor: Some(Arc::new(StandIn { offline: true, ..StandIn::default() })), ..writer(&root) };
        assert_eq!(Ops::new(&offline, false, None).panel_delete("Content/Map.umap").unwrap_err(), UEFN_OFFLINE);
        let ed = open_on(&root);
        let w = Writer { editor: Some(ed.clone()), ..writer(&root) };
        let ops = Ops::new(&w, false, None);
        // The stand-in deletes nothing, so what is left goes to the trash after UEFN's delete.
        assert!(ops.panel_delete("Content/Map.umap").unwrap()["trash_token"].is_string());
        ops.panel_delete("Content/Meshes").unwrap();
        let calls = ed.calls.lock().unwrap().clone();
        assert_eq!(calls, ["get_project_info {}", r#"delete_asset {"asset_path":"/Isle/Map"}"#, "get_project_info {}", r#"delete_directory {"directory":"/Isle/Meshes"}"#]);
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
