//! Keeps a big project folder in a volume of the VM the same as on the PC.
//!
//! The heart is [`plan`]: both sides' listings and the list they last agreed on go in, one
//! action per changed path comes out. It touches no disk. What can't be done is a named
//! [`Problem`]; its paths stay as they are on both sides and the rest goes on.
//!
//! [`round`] carries a plan out through [`Remote`], the copy in the VM: files travel as one
//! tar each way, are written beside their place and renamed into it, and a file that changed
//! since it was listed is left for the next round. [`run`] is a synced folder's own thread.
//! The volume holds `files` (what containers see) and `stage` (what is still arriving).

#![allow(clippy::disallowed_methods)] // each sync has its own thread; `tab` goes through spawn_blocking

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::panel::{refusal, unsupported};
use super::volumes::{Actor, Kind as VolumeKind, VolumeEngine};
use super::{containers, image_archive, inventory, paths, vm};
use crate::api::Api;

type Fields = Map<String, Value>;

/// The file at the synced folder's root that says what stays out, in .dockerignore's form.
pub const IGNORE_FILE: &str = ".syncignore";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Pc,
    Vm,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    /// A link and where it points.
    Link(String),
}

/// One path of one side as it is now. Paths are relative, with `/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub kind: Kind,
    pub size: u64,
    pub time: i64,
    /// Read only for the paths [`to_hash`] names.
    pub hash: Option<String>,
}

/// One path as both sides had it after the last round. Each side keeps its own time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Agreed {
    pub kind: Kind,
    pub size: u64,
    pub pc_time: i64,
    pub vm_time: i64,
    /// None after the first fill: 90,000 files are not read just to be hashed.
    pub hash: Option<String>,
}

pub type Tree = BTreeMap<String, Entry>;
pub type AgreedTree = BTreeMap<String, Agreed>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    ToVm(String),
    ToPc(String),
    /// A folder goes only when it is empty: a refused removal keeps its agreed row.
    DeleteVm(String),
    DeletePc(String),
    /// Newly ignored: leaves the VM's copy and the agreed list, stays on the PC.
    DropVm(String),
    /// Both changed: the PC's file keeps `path` on both sides, the VM's becomes `saved_as`.
    Conflict { path: String, saved_as: String },
    /// Nothing to copy, only the agreed list to bring up to date.
    Agree(String),
    /// Gone on both sides, or ignored now: only its agreed row goes.
    Forget(String),
}

impl Action {
    pub fn path(&self) -> &str {
        match self {
            Action::ToVm(path) | Action::ToPc(path) | Action::DeleteVm(path) | Action::DeletePc(path) | Action::DropVm(path) | Action::Agree(path) | Action::Forget(path) => path,
            Action::Conflict { path, .. } => path,
        }
    }

    fn removes(&self) -> bool {
        matches!(self, Action::DeleteVm(_) | Action::DeletePc(_) | Action::DropVm(_))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trouble {
    CaseTwins,
    LinkRefused,
    /// It points out of the synced folder: never followed, never copied.
    LinkOut,
    BadName,
    /// A folder on one side, a file on the other.
    KindClash,
    /// One side lists nothing at all: a lost folder or volume, never read as 'delete everything'.
    SideEmpty(Side),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub trouble: Trouble,
    pub paths: Vec<String>,
}

impl Problem {
    pub fn text(&self) -> String {
        let names = self.paths.join(", ");
        match self.trouble {
            Trouble::CaseTwins => format!("{names}: these names differ only in upper and lower case, and this PC can't keep them apart. Rename one."),
            Trouble::LinkRefused => format!("{names}: Windows doesn't let Ducky create this link. It stays in the VM only. Turn on Developer Mode in Windows to sync links."),
            Trouble::LinkOut => format!("{names}: this link points out of the synced folder, so it is skipped."),
            Trouble::BadName => format!("{names}: Windows doesn't allow this name. It stays in the VM only."),
            Trouble::KindClash => format!("{names}: this is a folder on one side and a file on the other. Rename one."),
            Trouble::SideEmpty(Side::Pc) => "The folder on this PC is empty or can't be read. Nothing was deleted in the VM.".into(),
            Trouble::SideEmpty(Side::Vm) => "The copy in the VM is empty. Nothing was deleted on this PC. Remove the sync and add it again to fill it.".into(),
        }
    }
}

/// What this PC's file system can hold.
#[derive(Debug, Clone, Copy)]
pub struct PcRules {
    /// `A` and `a` are one name (Windows, macOS).
    pub folds_case: bool,
    pub windows_names: bool,
    pub can_link: bool,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Round {
    /// In the order to run them: removals first (deepest first), then the rest, parents first.
    pub actions: Vec<Action>,
    pub problems: Vec<Problem>,
}

/// `.syncignore`: .dockerignore's rules. The last line that matches a path or one of its
/// parents decides, and `!` takes a path back in.
#[derive(Debug, Default)]
pub struct Ignore {
    rules: Vec<(Regex, bool)>,
}

impl Ignore {
    pub fn parse(text: &str) -> Result<Ignore, String> {
        let mut rules = Vec::new();
        for (n, line) in text.trim_start_matches('\u{feff}').lines().enumerate() {
            if line.starts_with('#') {
                continue;
            }
            let line = line.trim();
            let (line, ignored) = match line.strip_prefix('!') {
                Some(rest) => (rest.trim(), false),
                None => (line, true),
            };
            let parts: Vec<&str> = line.split('/').filter(|part| !part.is_empty() && *part != ".").collect();
            if parts.is_empty() {
                continue;
            }
            let rule = pattern(&parts.join("/")).and_then(|rule| Regex::new(&rule).ok());
            let Some(rule) = rule else {
                return Err(format!("{IGNORE_FILE} line {}: '{line}' is not a pattern Ducky can read.", n + 1));
            };
            rules.push((rule, ignored));
        }
        Ok(Ignore { rules })
    }

    pub fn ignores(&self, path: &str) -> bool {
        self.rules.iter().rev().find(|(rule, _)| rule.is_match(path)).is_some_and(|(_, ignored)| *ignored)
    }

    /// A listing may skip this whole folder: ignored, and no `!` line could take a part back in.
    pub fn prunes(&self, dir: &str) -> bool {
        self.rules.iter().all(|(_, ignored)| *ignored) && self.ignores(dir)
    }
}

/// A .dockerignore pattern as a regular expression that also matches everything below it.
fn pattern(glob: &str) -> Option<String> {
    let mut out = String::from("^");
    let mut chars = glob.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '*' if chars.peek() == Some(&'*') => {
                chars.next();
                if chars.peek() == Some(&'/') {
                    chars.next();
                    out.push_str("(?:.*/)?");
                } else {
                    out.push_str(".*");
                }
            }
            '*' => out.push_str("[^/]*"),
            '?' => out.push_str("[^/]"),
            '[' => {
                out.push('[');
                if chars.peek() == Some(&'^') {
                    out.push('^');
                    chars.next();
                }
                loop {
                    match chars.next()? {
                        ']' => break,
                        '-' => out.push('-'),
                        '\\' => out.push_str(&regex::escape(&chars.next()?.to_string())),
                        // `[`, `&` and `~` mean more to the regex crate than to Go.
                        c @ ('[' | '&' | '~' | '^') => out.extend(['\\', c]),
                        c => out.push(c),
                    }
                }
                out.push(']');
            }
            '\\' => out.push_str(&regex::escape(&chars.next()?.to_string())),
            c => out.push_str(&regex::escape(&c.to_string())),
        }
    }
    out.push_str("(?:/.*)?$");
    Some(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Change {
    Same,
    Edited,
    Gone,
}

fn change(now: Option<&Entry>, agreed: Option<&Agreed>, side: Side) -> Change {
    let (now, agreed) = match (now, agreed) {
        (None, None) => return Change::Same,
        (Some(_), None) => return Change::Edited,
        (None, Some(_)) => return Change::Gone,
        (Some(now), Some(agreed)) => (now, agreed),
    };
    let same = now.kind == agreed.kind
        && (now.kind != Kind::File
            || now.size == agreed.size && (now.time == time_of(agreed, side) || now.hash.is_some() && now.hash == agreed.hash));
    if same {
        Change::Same
    } else {
        Change::Edited
    }
}

fn time_of(agreed: &Agreed, side: Side) -> i64 {
    match side {
        Side::Pc => agreed.pc_time,
        Side::Vm => agreed.vm_time,
    }
}

/// A file whose time moved while its size stayed: only its hash says whether it changed.
fn unsure(now: &Entry, agreed: Option<&Agreed>, side: Side) -> bool {
    agreed.is_some_and(|agreed| now.kind == Kind::File && agreed.kind == Kind::File && agreed.hash.is_some() && now.size == agreed.size && now.time != time_of(agreed, side))
}

/// The files whose content must be read before [`plan`], per side: (PC, VM). Every other
/// path is settled by its size and time.
pub fn to_hash(pc: &Tree, vm: &Tree, agreed: &AgreedTree, ignore: &Ignore) -> (Vec<String>, Vec<String>) {
    let (mut here, mut there) = (Vec::new(), Vec::new());
    for (path, mine) in pc {
        let old = agreed.get(path);
        let theirs = vm.get(path);
        let twice = theirs.is_some_and(|theirs| {
            mine.kind == Kind::File && theirs.kind == Kind::File && mine.size == theirs.size && change(Some(mine), old, Side::Pc) == Change::Edited && change(Some(theirs), old, Side::Vm) == Change::Edited
        });
        if (twice || unsure(mine, old, Side::Pc)) && !ignore.ignores(path) {
            here.push(path.clone());
        }
        if twice && !ignore.ignores(path) {
            there.push(path.clone());
        }
    }
    for (path, theirs) in vm {
        if unsure(theirs, agreed.get(path), Side::Vm) && !ignore.ignores(path) {
            there.push(path.clone());
        }
    }
    there.sort();
    there.dedup();
    (here, there)
}

fn same_content(a: &Entry, b: &Entry) -> bool {
    a.kind == b.kind && (a.kind != Kind::File || a.size == b.size && a.hash.is_some() && a.hash == b.hash)
}

fn parents(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/').map(move |(at, _)| &path[..at])
}

fn under(path: &str, roots: &BTreeSet<String>) -> bool {
    !roots.is_empty() && (roots.contains(path) || parents(path).any(|parent| roots.contains(parent)))
}

/// Does a link at `path` point out of the synced folder?
fn leaves(path: &str, target: &str) -> bool {
    if target.is_empty() || target.starts_with(['/', '\\']) || target.as_bytes().get(1) == Some(&b':') {
        return true;
    }
    let mut depth = path.matches('/').count();
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." if depth == 0 => return true,
            ".." => depth -= 1,
            _ => depth += 1,
        }
    }
    false
}

/// One part of a path that Windows can't hold; `a:b` would even write into `a`.
fn windows_refuses(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or_default().trim_end().to_ascii_lowercase();
    let device = matches!(stem.as_str(), "con" | "prn" | "aux" | "nul")
        || (stem.starts_with("com") || stem.starts_with("lpt")) && matches!(stem.as_bytes(), [_, _, _, b'1'..=b'9']);
    device || name.ends_with(['.', ' ']) || name.chars().any(|c| c < ' ' || r#"<>:"\|?*"#.contains(c))
}

/// `name.conflict`, or `name.conflict-2` and on while that name is taken.
fn conflict_name(path: &str, taken: &dyn Fn(&str) -> bool) -> String {
    let first = format!("{path}.conflict");
    if !taken(&first) {
        return first;
    }
    (2..).map(|n| format!("{first}-{n}")).find(|name| !taken(name)).unwrap_or(first)
}

/// What to do so that both sides are the same again.
pub fn plan(pc: &Tree, vm: &Tree, agreed: &AgreedTree, ignore: &Ignore, rules: PcRules) -> Round {
    if !agreed.is_empty() {
        for (tree, side) in [(pc, Side::Pc), (vm, Side::Vm)] {
            if tree.is_empty() {
                return Round { actions: Vec::new(), problems: vec![Problem { trouble: Trouble::SideEmpty(side), paths: Vec::new() }] };
            }
        }
    }
    let mut actions: BTreeMap<&str, Action> = BTreeMap::new();
    let mut problems: Vec<Problem> = Vec::new();
    let mut blocked: BTreeSet<String> = BTreeSet::new();
    let paths: BTreeSet<&str> = pc.keys().chain(vm.keys()).chain(agreed.keys()).map(String::as_str).collect();
    // What the PC holds after the round, each with 'is a folder'.
    let mut after: BTreeMap<&str, bool> = BTreeMap::new();

    for path in paths {
        let (mine, theirs, old) = (pc.get(path), vm.get(path), agreed.get(path));
        let there = change(theirs, old, Side::Vm);
        let name = path.to_string();
        if ignore.ignores(path) {
            if old.is_some() {
                // Work done in the container since the last round is never thrown away.
                let action = if theirs.is_some() && there == Change::Same { Action::DropVm(name) } else { Action::Forget(name) };
                actions.insert(path, action);
            }
            continue;
        }
        let here = change(mine, old, Side::Pc);
        let action = match (here, there) {
            (Change::Same, Change::Same) => {
                let touched = |now: Option<&Entry>, side| now.zip(old).is_some_and(|(now, old)| now.kind == Kind::File && now.time != time_of(old, side));
                (touched(mine, Side::Pc) || touched(theirs, Side::Vm)).then_some(Action::Agree(name))
            }
            (Change::Gone, Change::Gone) => Some(Action::Forget(name)),
            (Change::Gone, Change::Same) => Some(Action::DeleteVm(name)),
            (Change::Same, Change::Gone) => Some(Action::DeletePc(name)),
            // An edit wins over a delete.
            (Change::Edited, Change::Same | Change::Gone) => Some(Action::ToVm(name)),
            (Change::Same | Change::Gone, Change::Edited) => Some(Action::ToPc(name)),
            (Change::Edited, Change::Edited) => match (mine, theirs) {
                (Some(mine), Some(theirs)) if same_content(mine, theirs) => Some(Action::Agree(name)),
                (Some(mine), Some(theirs)) if mine.kind == Kind::Dir || theirs.kind == Kind::Dir => {
                    blocked.insert(name.clone());
                    problems.push(Problem { trouble: Trouble::KindClash, paths: vec![name] });
                    None
                }
                _ => {
                    let taken = |name: &str| {
                        let has = |tree: &Tree| tree.contains_key(name) || rules.folds_case && tree.keys().any(|key| key.to_lowercase() == name.to_lowercase());
                        has(pc) || has(vm) || ignore.ignores(name)
                    };
                    Some(Action::Conflict { saved_as: conflict_name(path, &taken), path: name })
                }
            },
        };
        let (written, on_pc) = match &action {
            Some(Action::ToPc(_) | Action::Conflict { .. }) => (theirs, true),
            Some(Action::ToVm(_)) => (mine, false),
            _ => (None, false),
        };
        if let Some(written) = written.filter(|_| !under(path, &blocked)) {
            let last = path.rsplit('/').next().unwrap_or(path);
            let trouble = if matches!(&written.kind, Kind::Link(target) if leaves(path, target)) {
                Some(Trouble::LinkOut)
            } else if on_pc && rules.windows_names && windows_refuses(last) {
                Some(Trouble::BadName)
            } else if on_pc && matches!(written.kind, Kind::Link(_)) && !rules.can_link {
                Some(Trouble::LinkRefused)
            } else {
                None
            };
            if let Some(trouble) = trouble {
                blocked.insert(path.to_string());
                problems.push(Problem { trouble, paths: vec![path.to_string()] });
            }
        }
        let left = match &action {
            Some(Action::ToPc(_)) => theirs,
            Some(Action::DeletePc(_)) => None,
            _ => mine,
        };
        if let Some(left) = left {
            after.insert(path, left.kind == Kind::Dir);
        }
        if let Some(action) = action {
            actions.insert(path, action);
        }
    }

    // Names that would clash on the PC once the round is done; nothing changed, nothing new.
    if !actions.is_empty() {
        if rules.folds_case {
            let mut groups: BTreeMap<String, Vec<&str>> = BTreeMap::new();
            for path in after.keys() {
                groups.entry(path.to_lowercase()).or_default().push(path);
            }
            for group in groups.into_values().filter(|group| group.len() > 1) {
                // Parents come first, so what lies in a blocked folder is not reported again.
                let group: Vec<&str> = group.into_iter().filter(|path| !under(path, &blocked)).collect();
                if group.len() < 2 {
                    continue;
                }
                let known = group.iter().copied().find(|path| agreed.contains_key(*path) && pc.contains_key(*path));
                blocked.extend(group.iter().filter(|path| Some(**path) != known).map(|path| path.to_string()));
                problems.push(Problem { trouble: Trouble::CaseTwins, paths: group.iter().map(|path| path.to_string()).collect() });
            }
        }
        for path in after.keys() {
            let file = parents(path).find(|parent| after.get(parent) == Some(&false));
            if let Some(file) = file.filter(|file| !under(file, &blocked)) {
                blocked.insert(file.to_string());
                problems.push(Problem { trouble: Trouble::KindClash, paths: vec![file.to_string()] });
            }
        }
    }

    let (removals, others): (Vec<Action>, Vec<Action>) = actions.into_values().filter(|action| !under(action.path(), &blocked)).partition(Action::removes);
    Round { actions: removals.into_iter().rev().chain(others).collect(), problems }
}

// ── the agreed list on disk ─────────────────────────────────────────────────

/// The agreed list and its file: one JSON line per change, so saving one file writes one
/// line, not 90,000. The file is written new once the old lines outnumber the rows.
#[derive(Default)]
pub struct AgreedList {
    file: Option<PathBuf>,
    pub rows: AgreedTree,
    lines: usize,
    news: Vec<String>,
    /// The last write was cut off: the next one writes the file new.
    torn: bool,
}

fn row_line(path: &str, row: Option<&Agreed>) -> String {
    let Some(row) = row else { return json!([path]).to_string() };
    let (kind, link) = match &row.kind {
        Kind::File => ("f", None),
        Kind::Dir => ("d", None),
        Kind::Link(target) => ("l", Some(target)),
    };
    json!([path, kind, row.size, row.pc_time, row.vm_time, row.hash, link]).to_string()
}

fn line_row(line: &str) -> Option<(String, Option<Agreed>)> {
    let row: Value = serde_json::from_str(line).ok()?;
    let path = row[0].as_str()?.to_string();
    let kind = match row[1].as_str() {
        None => return Some((path, None)),
        Some("d") => Kind::Dir,
        Some("l") => Kind::Link(row[6].as_str()?.to_string()),
        Some(_) => Kind::File,
    };
    let agreed = Agreed { kind, size: row[2].as_u64()?, pc_time: row[3].as_i64()?, vm_time: row[4].as_i64()?, hash: row[5].as_str().map(String::from) };
    Some((path, Some(agreed)))
}

impl AgreedList {
    pub fn open(file: PathBuf) -> Result<AgreedList, String> {
        let text = match fs::read_to_string(&file) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
            Err(error) => return Err(format!("The list of synced files can't be read: {error}")),
        };
        let mut list = AgreedList { file: Some(file), torn: !text.is_empty() && !text.ends_with('\n'), ..AgreedList::default() };
        for line in text.lines() {
            list.lines += 1;
            match line_row(line) {
                Some((path, Some(row))) => drop(list.rows.insert(path, row)),
                Some((path, None)) => drop(list.rows.remove(&path)),
                None => {} // a cut line: that path is compared by content again
            }
        }
        Ok(list)
    }

    fn set(&mut self, path: &str, row: Option<Agreed>) {
        if self.file.is_some() {
            self.news.push(row_line(path, row.as_ref()));
        }
        match row {
            Some(row) => self.rows.insert(path.to_string(), row),
            None => self.rows.remove(path),
        };
    }

    pub fn save(&mut self) -> Result<(), String> {
        let news = std::mem::take(&mut self.news);
        let Some(file) = self.file.as_ref().filter(|_| !news.is_empty()) else { return Ok(()) };
        let written = if self.torn || self.lines + news.len() > 2 * self.rows.len() + 1000 {
            let fresh = file.with_extension("new");
            self.lines = self.rows.len();
            fs::File::create(&fresh)
                .and_then(|out| {
                    let mut out = BufWriter::new(out);
                    for (path, row) in &self.rows {
                        writeln!(out, "{}", row_line(path, Some(row)))?;
                    }
                    out.flush()
                })
                .and_then(|()| fs::rename(&fresh, file))
        } else {
            self.lines += news.len();
            let text = news.join("\n") + "\n";
            fs::OpenOptions::new().create(true).append(true).open(file).and_then(|mut out| out.write_all(text.as_bytes()))
        };
        self.torn = written.is_err();
        written.map_err(|error| format!("The list of synced files can't be saved: {error}"))
    }
}

// ── tar, both ways ──────────────────────────────────────────────────────────

const BLOCK: usize = 512;
/// A file up to this size is read before its header is written, so its length is never wrong.
const WHOLE: u64 = 8 * 1024 * 1024;

struct TarRow {
    name: String,
    kind: Kind,
    size: u64,
    time: i64,
    /// Windows files have no such mode.
    #[cfg_attr(not(unix), allow(dead_code))]
    mode: u32,
}

fn tar_header(name: &str, kind: u8, size: u64, mode: u32, time: i64, link: &str) -> [u8; BLOCK] {
    let mut block = [0u8; BLOCK];
    let mut put = |at: usize, len: usize, bytes: &[u8]| {
        let len = len.min(bytes.len());
        block[at..at + len].copy_from_slice(&bytes[..len]);
    };
    put(0, 100, name.as_bytes());
    put(100, 8, format!("{mode:07o}\0").as_bytes());
    put(108, 8, b"0000000\0");
    put(116, 8, b"0000000\0");
    // Past 8 GB the pax record says the size.
    put(124, 12, format!("{:011o}\0", if size < 1 << 33 { size } else { 0 }).as_bytes());
    put(136, 12, format!("{:011o}\0", (time.max(0) / 1_000_000_000).min((1 << 33) - 1)).as_bytes());
    put(148, 8, b"        ");
    put(156, 1, &[kind]);
    put(157, 100, link.as_bytes());
    put(257, 8, b"ustar\x0000");
    let sum: u32 = block.iter().map(|byte| u32::from(*byte)).sum();
    block[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    block
}

fn pax_record(key: &str, value: &str) -> String {
    let rest = key.len() + value.len() + 3;
    let mut len = rest + 1;
    while len != rest + len.to_string().len() {
        len = rest + len.to_string().len();
    }
    format!("{len} {key}={value}\n")
}

fn pad(out: &mut dyn Write, size: u64) -> io::Result<()> {
    let over = (size % BLOCK as u64) as usize;
    out.write_all(&[0u8; BLOCK][..if over == 0 { 0 } else { BLOCK - over }])
}

/// One entry's headers; its `size` bytes and [`pad`] follow.
fn tar_entry(out: &mut dyn Write, name: &str, kind: &Kind, size: u64, mode: u32, time: i64) -> io::Result<()> {
    let time = time.max(0);
    let (byte, link) = match kind {
        Kind::File => (b'0', ""),
        Kind::Dir => (b'5', ""),
        Kind::Link(target) => (b'2', target.as_str()),
    };
    let mut pax = pax_record("path", name) + &pax_record("mtime", &format!("{}.{:09}", time / 1_000_000_000, time % 1_000_000_000)) + &pax_record("size", &size.to_string());
    if !link.is_empty() {
        pax += &pax_record("linkpath", link);
    }
    out.write_all(&tar_header("pax", b'x', pax.len() as u64, 0o644, 0, ""))?;
    out.write_all(pax.as_bytes())?;
    pad(out, pax.len() as u64)?;
    out.write_all(&tar_header(name, byte, size, mode, time, link))
}

/// `1700000000.123456789` as nanoseconds.
fn nanos(text: &str) -> Option<i64> {
    let (whole, part) = text.trim().split_once('.').unwrap_or((text.trim(), ""));
    let part: String = part.chars().chain("000000000".chars()).take(9).collect();
    let below = whole.starts_with('-');
    let whole: i64 = whole.parse().ok()?;
    let part: i64 = part.parse().ok()?;
    whole.checked_mul(1_000_000_000)?.checked_add(if below { -part } else { part })
}

fn octal(field: &[u8]) -> u64 {
    let text = String::from_utf8_lossy(field);
    u64::from_str_radix(text.trim_matches(|c: char| c == '\0' || c == ' '), 8).unwrap_or(0)
}

fn text_field(field: &[u8]) -> String {
    String::from_utf8_lossy(field.split(|byte| *byte == 0).next().unwrap_or_default()).into_owned()
}

/// Each entry of a tar as GNU tar (`--format=posix`) and [`tar_entry`] write it. An archive
/// that ends without its closing block was cut off: an error, after the entries it had.
fn untar(input: &mut dyn Read, each: &mut dyn FnMut(TarRow, &mut dyn Read) -> Result<(), String>) -> Result<(), String> {
    let cut = |error: io::Error| format!("The copy was cut off: {error}");
    let mut said: BTreeMap<String, String> = BTreeMap::new();
    loop {
        let mut block = [0u8; BLOCK];
        input.read_exact(&mut block).map_err(cut)?;
        if block.iter().all(|byte| *byte == 0) {
            io::copy(input, &mut io::sink()).map_err(cut)?;
            return Ok(());
        }
        let own = octal(&block[124..136]);
        if matches!(block[156], b'x' | b'g') {
            let mut data = vec![0u8; own.min(1 << 20) as usize];
            input.read_exact(&mut data).map_err(cut)?;
            io::copy(&mut (&mut *input).take((BLOCK as u64 - own % BLOCK as u64) % BLOCK as u64), &mut io::sink()).map_err(cut)?;
            if block[156] == b'x' {
                let mut rest = &data[..];
                while let Some(space) = rest.iter().position(|byte| *byte == b' ') {
                    let len: usize = String::from_utf8_lossy(&rest[..space]).parse().unwrap_or(0);
                    if len <= space + 1 || len > rest.len() {
                        return Err("The copy arrived damaged.".into());
                    }
                    if let Some((key, value)) = String::from_utf8_lossy(&rest[space + 1..len - 1]).split_once('=') {
                        said.insert(key.into(), value.into());
                    }
                    rest = &rest[len..];
                }
            }
            continue;
        }
        let said = std::mem::take(&mut said);
        let size = said.get("size").and_then(|size| size.parse().ok()).unwrap_or(own);
        let kind = match block[156] {
            b'5' => Kind::Dir,
            b'2' => Kind::Link(said.get("linkpath").cloned().unwrap_or_else(|| text_field(&block[157..257]))),
            _ => Kind::File,
        };
        let row = TarRow {
            name: said.get("path").cloned().unwrap_or_else(|| text_field(&block[..100])),
            size: if kind == Kind::File { size } else { 0 },
            kind,
            time: said.get("mtime").and_then(|time| nanos(time)).unwrap_or(octal(&block[136..148]) as i64 * 1_000_000_000),
            mode: octal(&block[100..108]) as u32,
        };
        let mut data = (&mut *input).take(size.div_ceil(BLOCK as u64) * BLOCK as u64);
        each(row, &mut (&mut data).take(size))?;
        io::copy(&mut data, &mut io::sink()).map_err(cut)?;
        if data.limit() > 0 {
            return Err("The copy was cut off.".into());
        }
    }
}

// ── this PC's side ──────────────────────────────────────────────────────────

/// The most files one synced folder may hold.
pub const MAX_FILES: usize = 2_000_000;
/// A file on its way into its place on the PC; never listed.
const ARRIVING: &str = ".ducky-sync-";
/// Kept free on either disk.
const SPARE: u64 = 64 * 1024 * 1024;

fn time_ns(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(after) => after.as_nanos() as i64,
        Err(before) => -(before.duration().as_nanos() as i64),
    }
}

/// A link's target with `/`, relative when it points inside the folder (Windows junctions
/// are always absolute).
fn link_text(root: &Path, path: &str, target: &Path) -> String {
    let plain = |text: String| if cfg!(windows) { text.trim_start_matches(r"\\?\").replace('\\', "/") } else { text };
    let (target, root) = (plain(target.to_string_lossy().into_owned()), plain(root.to_string_lossy().into_owned()));
    let inside = target.get(..root.len()).filter(|head| if cfg!(windows) { head.eq_ignore_ascii_case(&root) } else { *head == root });
    match inside.map(|_| &target[root.len()..]) {
        Some(rest) if rest.starts_with('/') => "../".repeat(path.matches('/').count()) + rest.trim_start_matches('/'),
        _ => target,
    }
}

fn entry_of(root: &Path, path: &str, meta: &fs::Metadata) -> Option<Entry> {
    let kind = if meta.is_symlink() {
        // An unread target counts as one that leaves the folder: named, never a delete.
        Kind::Link(fs::read_link(root.join(path)).map(|target| link_text(root, path, &target)).unwrap_or_default())
    } else if meta.is_dir() {
        Kind::Dir
    } else if meta.is_file() {
        Kind::File
    } else {
        return None;
    };
    let size = if kind == Kind::File { meta.len() } else { 0 };
    Some(Entry { kind, size, time: meta.modified().map(time_ns).unwrap_or(0), hash: None })
}

/// The path as it is now; links are read, never followed.
fn look(root: &Path, path: &str) -> Option<Entry> {
    entry_of(root, path, &fs::symlink_metadata(root.join(path)).ok()?)
}

/// Everything in the folder. A folder that can't be read is an error, never 'nothing there'.
fn list_pc(root: &Path, ignore: &Ignore) -> Result<Tree, String> {
    let mut out = Tree::new();
    let mut folders = vec![String::new()];
    while let Some(folder) = folders.pop() {
        let unread = |error: io::Error| format!("{} can't be read: {error}", root.join(&folder).display());
        let entries = match fs::read_dir(root.join(&folder)) {
            Ok(entries) => entries,
            Err(error) if !folder.is_empty() && error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(unread(error)),
        };
        for entry in entries {
            let entry = entry.map_err(unread)?;
            // A name that isn't text can't be told apart from another one: left alone.
            let Ok(name) = entry.file_name().into_string() else { continue };
            if name.starts_with(ARRIVING) {
                continue;
            }
            let path = if folder.is_empty() { name } else { format!("{folder}/{name}") };
            let meta = match entry.metadata() {
                Ok(meta) => meta,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(unread(error)), // unread is not deleted
            };
            let Some(row) = entry_of(root, &path, &meta) else { continue };
            if row.kind == Kind::Dir && !ignore.prunes(&path) {
                folders.push(path.clone());
            }
            out.insert(path, row);
            if out.len() > MAX_FILES {
                return Err(too_many());
            }
        }
    }
    Ok(out)
}

fn too_many() -> String {
    format!("This folder holds more than {MAX_FILES} files. Name what to leave out in {IGNORE_FILE}.")
}

fn hash_file(path: &Path) -> Option<String> {
    let mut file = fs::File::open(path).ok()?;
    let mut hasher = Sha256::new();
    io::copy(&mut file, &mut hasher).ok()?;
    Some(hex(&hasher.finalize()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Every folder above `path` is a real folder of the PC, not a link out of it.
fn parents_real(root: &Path, path: &str, make: bool) -> bool {
    parents(path).all(|parent| match fs::symlink_metadata(root.join(parent)) {
        Ok(meta) => meta.is_dir() && !meta.is_symlink(),
        Err(_) => make && fs::create_dir(root.join(parent)).is_ok(),
    })
}

fn unchanged(root: &Path, path: &str, seen: Option<&Entry>) -> bool {
    match (look(root, path), seen) {
        (None, None) => true,
        (Some(now), Some(seen)) => now.kind == seen.kind && now.size == seen.size && (now.kind != Kind::File || now.time == seen.time),
        _ => false,
    }
}

fn remove_at(at: &Path, kind: &Kind) -> io::Result<()> {
    match kind {
        Kind::Dir => fs::remove_dir(at),
        Kind::File => fs::remove_file(at),
        // On Windows a link to a folder goes as a folder.
        Kind::Link(_) => fs::remove_file(at).or_else(|_| fs::remove_dir(at)),
    }
}

/// False: it changed since the listing, is in use, or is a folder that isn't empty.
fn remove_here(root: &Path, path: &str, seen: Option<&Entry>) -> bool {
    let Some(seen) = seen else { return true };
    if look(root, path).is_none() {
        return true;
    }
    parents_real(root, path, false) && unchanged(root, path, Some(seen)) && remove_at(&root.join(path), &seen.kind).is_ok()
}

fn make_link(root: &Path, path: &str, target: &str) -> io::Result<()> {
    #[cfg(windows)]
    {
        let at = root.join(path);
        let folder = at.parent().is_some_and(|parent| parent.join(target).is_dir());
        let target = target.replace('/', "\\");
        if folder { std::os::windows::fs::symlink_dir(target, at) } else { std::os::windows::fs::symlink_file(target, at) }
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, root.join(path))
    }
}

fn full(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::StorageFull
}

/// Writes one arrived file or link into its place. Ok(None): it was changed or is in use, so
/// it waits for the next round. A full disk is an error that stops the round.
fn place_here(root: &Path, path: &str, seen: Option<&Entry>, row: &TarRow, data: &mut dyn Read) -> Result<Option<i64>, String> {
    if !parents_real(root, path, true) || !unchanged(root, path, seen) {
        return Ok(None);
    }
    let at = root.join(path);
    if let Kind::Link(target) = &row.kind {
        let cleared = seen.is_none_or(|seen| remove_at(&at, &seen.kind).is_ok());
        return Ok((cleared && make_link(root, path, target).is_ok()).then_some(row.time));
    }
    let arriving = at.with_file_name(format!("{ARRIVING}{}", crate::api::uuid4()));
    let written = (|| -> io::Result<i64> {
        let mut file = fs::File::create(&arriving)?;
        if io::copy(data, &mut file)? != row.size {
            return Err(io::ErrorKind::UnexpectedEof.into()); // cut off: never put in place
        }
        file.set_modified(UNIX_EPOCH + Duration::from_nanos(row.time.max(0) as u64))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(row.mode & 0o777))?;
        }
        // What this disk made of the time: Windows keeps it to 100 ns.
        let time = file.metadata()?.modified().map(time_ns)?;
        drop(file);
        if seen.is_some_and(|seen| seen.kind == Kind::Dir) {
            fs::remove_dir(&at)?;
        }
        fs::rename(&arriving, &at)?;
        Ok(time)
    })();
    match written {
        Ok(time) => Ok(Some(time)),
        Err(error) => {
            let _ = fs::remove_file(&arriving);
            if full(&error) { Err(disk_full(Side::Pc)) } else { Ok(None) }
        }
    }
}

fn disk_full(side: Side) -> String {
    match side {
        Side::Pc => "This PC's disk is full, so the sync stopped. Free some space; it goes on by itself.".into(),
        Side::Vm => "The Linux VM's disk is full, so the sync stopped. Free some space in the Sandbox tab's Storage; it goes on by itself.".into(),
    }
}

// ── one round ───────────────────────────────────────────────────────────────

/// What a closure hands over or takes, as a stream.
pub type Feed<'a> = &'a mut dyn FnMut(&mut dyn Write) -> Result<(), String>;
pub type Take<'a> = &'a mut dyn FnMut(&mut dyn Read) -> Result<(), String>;

/// The copy in the VM.
pub trait Remote {
    fn list(&self) -> Result<Tree, String>;
    fn hashes(&self, paths: &[String]) -> Result<BTreeMap<String, String>, String>;
    /// Runs a [`pack`]ed archive's steps; answers the paths it left alone.
    fn place(&self, feed: Feed) -> Result<BTreeSet<String>, String>;
    /// The files as a tar; one that is gone by now is left out.
    fn fetch(&self, paths: &[String], take: Take) -> Result<(), String>;
    fn free(&self) -> Result<u64, String>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Remove,
    Folder,
    File,
    Move,
}

/// One step in the VM: done only while the path is still as it was listed.
struct Put<'a> {
    step: Step,
    path: &'a str,
    /// Where a [`Step::Move`] goes.
    to: &'a str,
    seen: Option<&'a Entry>,
}

/// How the VM's script names a path's state: `-`, `d`, or size and whole seconds.
fn state_word(seen: Option<&Entry>) -> String {
    match seen {
        None => "-".into(),
        Some(Entry { kind: Kind::Dir, .. }) => "d".into(),
        // A link's size is its target's length, as lstat says it.
        Some(Entry { kind: Kind::Link(target), time, .. }) => format!("{}:{}", target.len(), time.div_euclid(1_000_000_000)),
        Some(entry) => format!("{}:{}", entry.size, entry.time.div_euclid(1_000_000_000)),
    }
}

/// Linux programs of any user may write the copy, as they may on a folder of the PC.
fn mode_of(meta: &fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 != 0 { 0o777 } else { 0o666 }
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        0o777 // Windows has no 'may run' mark: a script must still start
    }
}

/// Writes the archive [`Remote::place`] takes: the files under `f/`, then the steps in `e`.
/// The steps come last, so an archive that was cut off changes nothing. Answers what was sent.
fn pack(root: &Path, puts: &[Put], out: &mut dyn Write) -> Result<BTreeMap<String, Agreed>, String> {
    let lost = |error: io::Error| format!("The VM stopped taking files: {error}");
    let mut sent = BTreeMap::new();
    let mut steps = Vec::new();
    for put in puts {
        if put.step == Step::File {
            let Some(row) = look(root, put.path) else { continue };
            let name = format!("f/{}", put.path);
            let mut agreed = Agreed { kind: row.kind.clone(), size: row.size, pc_time: row.time, vm_time: row.time.max(0), hash: None };
            match &row.kind {
                Kind::Dir => continue, // it became a folder meanwhile: the next round's
                Kind::Link(_) => tar_entry(out, &name, &row.kind, 0, 0o777, row.time).map_err(lost)?,
                Kind::File => {
                    // In use by another program: the next round tries again.
                    let Ok(mut file) = fs::File::open(root.join(put.path)) else { continue };
                    let Ok(meta) = file.metadata() else { continue };
                    if meta.len() <= WHOLE {
                        let mut data = Vec::with_capacity(meta.len() as usize);
                        if file.read_to_end(&mut data).is_err() {
                            continue;
                        }
                        agreed.size = data.len() as u64;
                        agreed.hash = Some(hex(&Sha256::digest(&data)));
                        tar_entry(out, &name, &row.kind, agreed.size, mode_of(&meta), row.time).map_err(lost)?;
                        out.write_all(&data).map_err(lost)?;
                    } else {
                        agreed.size = meta.len();
                        tar_entry(out, &name, &row.kind, agreed.size, mode_of(&meta), row.time).map_err(lost)?;
                        let copied = copy_exact(&mut file, out, agreed.size).map_err(lost)?;
                        if !copied {
                            pad(out, agreed.size).map_err(lost)?;
                            continue; // it got shorter while it was read: sent, never put in place
                        }
                    }
                    pad(out, agreed.size).map_err(lost)?;
                }
            }
            sent.insert(put.path.to_string(), agreed);
        }
        let word = match put.step {
            Step::Remove => "r",
            Step::Folder => "d",
            Step::File => "f",
            Step::Move => "m",
        };
        steps.extend([word, &state_word(put.seen), put.path].join("\0").into_bytes());
        steps.push(0);
        if put.step == Step::Move {
            steps.extend(put.to.as_bytes());
            steps.push(0);
        }
    }
    tar_entry(out, "e", &Kind::File, steps.len() as u64, 0o600, 0).map_err(lost)?;
    out.write_all(&steps).map_err(lost)?;
    pad(out, steps.len() as u64).map_err(lost)?;
    out.write_all(&[0u8; 2 * BLOCK]).map_err(lost)?;
    Ok(sent)
}

/// Exactly `size` bytes, zeros for what the file no longer has; false when it was short.
fn copy_exact(file: &mut fs::File, out: &mut dyn Write, size: u64) -> io::Result<bool> {
    let mut left = size;
    let mut buffer = vec![0u8; 256 * 1024];
    while left > 0 {
        let want = left.min(buffer.len() as u64) as usize;
        let got = file.read(&mut buffer[..want]).unwrap_or(0);
        if got == 0 {
            io::copy(&mut io::repeat(0).take(left), out)?;
            return Ok(false);
        }
        out.write_all(&buffer[..got])?;
        left -= got as u64;
    }
    Ok(true)
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Report {
    pub files: usize,
    pub links: usize,
    pub bytes: u64,
    pub problems: Vec<String>,
    /// The saved second versions of files both sides changed.
    pub conflicts: Vec<String>,
    /// Paths that changed or were in use meanwhile: another round takes them.
    pub left: Vec<String>,
    /// How many paths this round copied or removed.
    pub moved: usize,
}

/// The file a saved second version belongs to: `a.txt` for `a.txt.conflict-2`.
fn conflict_of(path: &str) -> Option<&str> {
    let (file, rest) = path.rsplit_once(".conflict")?;
    let numbered = rest.strip_prefix('-').is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    (!file.is_empty() && !file.ends_with('/') && (rest.is_empty() || numbered)).then_some(file)
}

/// Lists both sides, plans, and does it. What was finished is in the agreed list (and saved)
/// even when the round stops half way.
pub fn round(root: &Path, vm: &dyn Remote, list: &mut AgreedList, rules: PcRules, pc_free: &dyn Fn() -> u64) -> Result<Report, String> {
    let ignore = match fs::read_to_string(root.join(IGNORE_FILE)) {
        Ok(text) => Ignore::parse(&text)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ignore::default(),
        // Unread, it would ignore nothing and copy what the person left out.
        Err(error) => return Err(format!("{IGNORE_FILE} can't be read: {error}")),
    };
    let mut pc = list_pc(root, &ignore)?;
    let mut there = vm.list()?;
    if there.len() > MAX_FILES {
        return Err(too_many());
    }
    let (here_unsure, there_unsure) = to_hash(&pc, &there, &list.rows, &ignore);
    for path in here_unsure {
        let hash = hash_file(&root.join(&path));
        pc.entry(path).and_modify(|entry| entry.hash = hash);
    }
    if !there_unsure.is_empty() {
        for (path, hash) in vm.hashes(&there_unsure)? {
            there.entry(path).and_modify(|entry| entry.hash = Some(hash));
        }
    }
    let plan = plan(&pc, &there, &list.rows, &ignore, rules);
    let need = |tree: &Tree, pick: &dyn Fn(&Action) -> bool| plan.actions.iter().filter(|action| pick(action)).filter_map(|action| tree.get(action.path())).map(|entry| entry.size).sum::<u64>();
    let up = need(&pc, &|action| matches!(action, Action::ToVm(_) | Action::Conflict { .. }));
    if up > 0 && vm.free()? < up.saturating_add(SPARE) {
        return Err(disk_full(Side::Vm));
    }
    let down = need(&there, &|action| matches!(action, Action::ToPc(_) | Action::Conflict { .. }));
    if down > 0 && pc_free() < down.saturating_add(SPARE) {
        return Err(disk_full(Side::Pc));
    }
    let mut left = Vec::new();
    let done = act(root, vm, list, &pc, &there, &plan.actions, &mut left);
    list.save()?;
    done?;
    let mut report = Report { problems: plan.problems.iter().map(Problem::text).collect(), moved: plan.actions.len() - left.len().min(plan.actions.len()), left, ..Report::default() };
    for (path, row) in &list.rows {
        match row.kind {
            Kind::File => report.files += 1,
            Kind::Link(_) => report.links += 1,
            Kind::Dir => {}
        }
        report.bytes += row.size;
        if conflict_of(path).is_some_and(|file| list.rows.contains_key(file)) {
            report.conflicts.push(path.clone());
        }
    }
    Ok(report)
}

fn folder_row() -> Agreed {
    Agreed { kind: Kind::Dir, size: 0, pc_time: 0, vm_time: 0, hash: None }
}

fn act(root: &Path, vm: &dyn Remote, list: &mut AgreedList, pc: &Tree, there: &Tree, actions: &[Action], left: &mut Vec<String>) -> Result<(), String> {
    // 1. What needs no copy, and what goes from the PC.
    let mut wanted: BTreeMap<&str, &str> = BTreeMap::new(); // the VM's path -> its path here
    for action in actions {
        let path = action.path();
        match action {
            Action::Forget(_) => list.set(path, None),
            Action::Agree(_) => {
                let (Some(mine), Some(theirs)) = (pc.get(path), there.get(path)) else { continue };
                let hash = mine.hash.clone().or_else(|| theirs.hash.clone()).or_else(|| list.rows.get(path).and_then(|old| old.hash.clone()));
                list.set(path, Some(Agreed { kind: mine.kind.clone(), size: mine.size, pc_time: mine.time, vm_time: theirs.time, hash }));
            }
            Action::DeletePc(_) if remove_here(root, path, pc.get(path)) => list.set(path, None),
            Action::DeletePc(_) => left.push(path.into()),
            Action::ToPc(_) if there.get(path).is_some_and(|entry| entry.kind == Kind::Dir) => {
                let ready = parents_real(root, path, true)
                    && (pc.get(path).is_none_or(|seen| unchanged(root, path, Some(seen)) && remove_at(&root.join(path), &seen.kind).is_ok()));
                if ready && (fs::create_dir(root.join(path)).is_ok() || root.join(path).is_dir()) {
                    list.set(path, Some(folder_row()));
                } else {
                    left.push(path.into());
                }
            }
            Action::ToPc(_) => {
                wanted.insert(path, path);
            }
            Action::Conflict { saved_as, .. } => {
                wanted.insert(path, saved_as);
            }
            Action::ToVm(_) | Action::DeleteVm(_) | Action::DropVm(_) => {}
        }
    }
    // 2. From the VM to the PC.
    let mut saved: BTreeMap<String, Agreed> = BTreeMap::new();
    if !wanted.is_empty() {
        let mut missing: BTreeSet<&str> = wanted.keys().copied().collect();
        let names: Vec<String> = wanted.keys().map(|path| path.to_string()).collect();
        let fetched = vm.fetch(&names, &mut |input| {
            untar(input, &mut |row, data| {
                let name = row.name.trim_start_matches("./").trim_end_matches('/').to_string();
                // Only what was asked for is ever written here.
                let Some((path, to)) = wanted.get_key_value(name.as_str()) else { return Ok(()) };
                let Some(listed) = there.get(*path).filter(|listed| listed.kind == row.kind) else { return Ok(()) };
                let seen = if path == to { pc.get(*path) } else { None };
                let Some(pc_time) = place_here(root, to, seen, &row, data)? else { return Ok(()) };
                let hash = listed.hash.clone().filter(|_| listed.size == row.size && listed.time == row.time);
                let agreed = Agreed { kind: row.kind, size: row.size, pc_time, vm_time: row.time, hash };
                missing.remove(path);
                if path == to {
                    list.set(path, Some(agreed));
                } else {
                    saved.insert(path.to_string(), agreed);
                }
                Ok(())
            })
        });
        left.extend(missing.into_iter().map(String::from));
        fetched?;
    }
    // 3. The VM's side in one go.
    let mut puts: Vec<Put> = Vec::new();
    for action in actions {
        let path = action.path();
        let seen = there.get(path);
        match action {
            Action::DeleteVm(_) | Action::DropVm(_) => puts.push(Put { step: Step::Remove, path, to: "", seen }),
            Action::ToVm(_) => {
                let folder = pc.get(path).is_some_and(|entry| entry.kind == Kind::Dir);
                puts.push(Put { step: if folder { Step::Folder } else { Step::File }, path, to: "", seen });
            }
            Action::Conflict { saved_as, .. } if saved.contains_key(path) => {
                puts.push(Put { step: Step::Move, path, to: saved_as, seen });
                puts.push(Put { step: Step::File, path, to: "", seen: None });
            }
            _ => {}
        }
    }
    if puts.is_empty() {
        return Ok(());
    }
    let mut sent = BTreeMap::new();
    let refused = vm.place(&mut |out| {
        sent = pack(root, &puts, out)?;
        Ok(())
    })?;
    for put in &puts {
        if refused.contains(put.path) {
            if put.step != Step::Move {
                left.push(put.path.into());
            }
            continue;
        }
        match put.step {
            Step::Remove => list.set(put.path, None),
            Step::Folder => list.set(put.path, Some(folder_row())),
            Step::Move => list.set(put.to, saved.remove(put.path)),
            Step::File => match sent.remove(put.path) {
                Some(agreed) => list.set(put.path, Some(agreed)),
                None => left.push(put.path.into()),
            },
        }
    }
    Ok(())
}

// ── the copy in the VM ──────────────────────────────────────────────────────

/// Carries out a [`pack`]ed archive's steps with renames, so a watching program sees one
/// change per file and never half a file. Prints each path it left alone.
pub(super) const PLACE: &str = r#"
use strict; umask 0; $/ = "\0";
my ($s, $d) = ("/v/stage", "/v/files");
sub now { my @s = lstat $_[0]; return "-" unless @s; return -d _ ? "d" : "$s[7]:$s[9]" }
sub up { my $p = $_[0]; while ($p =~ m{/}g) { my $q = "$d/" . substr($p, 0, pos($p) - 1); mkdir $q unless -d $q } }
open my $e, "<", "$s/e" or die "the list of steps is missing\n";
sub part { my $x = <$e>; chomp $x if defined $x; return $x }
while (defined(my $k = part())) {
  my $want = part(); my $p = part(); my $to = $k eq "m" ? part() : "";
  my $t = "$d/$p"; my $now = now($t); my $ok = 0;
  if ($k eq "r" && $now eq "-" || $k eq "d" && $now eq "d") { $ok = 1 }
  elsif ($now eq $want) {
    if ($k eq "r") { $ok = $now eq "d" ? rmdir $t : unlink $t }
    elsif ($k eq "m") { $ok = rename $t, "$d/$to" }
    elsif ($k eq "d") { up($p); unlink $t if $now ne "-"; $ok = mkdir $t }
    else { up($p); rmdir $t if $now eq "d"; $ok = rename "$s/f/$p", $t }
  }
  print $p, "\0" unless $ok;
}
"#;

pub(super) const UNPACK: &str = r#"set -e; umask 0; rm -rf /v/stage; mkdir -p /v/stage /v/files; tar -C /v/stage --no-same-owner -xpf -; perl -e "$1"; rm -rf /v/stage"#;
const LIST: &str = r#"umask 0; mkdir -p /v/files; find /v/files -mindepth 1 -printf '%y %s %T@ %P\0%l\0'; printf 'end\0\0'"#;
const HASH: &str = r#"cat > /tmp/hash; cd /v/files; xargs -0 -r -a /tmp/hash sha256sum -z -- || true"#;
const FETCH: &str = r#"cat > /tmp/fetch; tar -C /v/files --format=posix --hard-dereference --no-recursion --ignore-failed-read --null --verbatim-files-from -T /tmp/fetch -cf - || true"#;
const FREE: &str = r#"df -B1 --output=avail /v | tail -n 1"#;
/// A line each time anything in the copy changed: contents, names, rights, deletes.
const WATCH: &str = r#"touch /tmp/then; while sleep 1; do touch /tmp/now; [ -n "$(find /v/files -cnewer /tmp/then -print -quit 2>/dev/null)" ] && echo changed; mv /tmp/now /tmp/then; done"#;

/// The volume through a small helper container that has nothing but the volume: no network,
/// a read-only system. It is labelled as a box, so it never keeps the VM awake.
pub struct PodmanVm {
    podman: Box<dyn Fn(&[&str]) -> Command + Send + Sync>,
    helper: String,
    volume: String,
    image: String,
    chat: String,
}

impl PodmanVm {
    fn run(&self, args: &[&str]) -> Result<String, String> {
        let out = (self.podman)(args).stdin(Stdio::null()).output().map_err(|error| format!("podman did not start: {error}"))?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        } else {
            Err(vm_said(&String::from_utf8_lossy(&out.stderr)))
        }
    }

    fn up(&self) -> bool {
        self.run(&["container", "inspect", "--format", "{{.State.Running}}", &self.helper]).is_ok_and(|said| said.trim() == "true")
    }

    fn start(&self) -> Result<(), String> {
        if self.up() {
            return Ok(());
        }
        let label = format!("ducky.chat={}", self.chat);
        self.run(&["volume", "create", "--ignore", "--label", &label, &self.volume])?;
        let mount = format!("{}:/v", self.volume);
        self.run(&[
            "run", "-d", "--rm", "--replace", "--name", &self.helper, "--label", "ducky.box=1", "--pull=never", "--network", "none", "--read-only", "--user", "0", "--cap-drop", "all",
            "--cap-add", "DAC_OVERRIDE", "--cap-add", "FOWNER", "--security-opt", "no-new-privileges", "--stop-timeout", "1", "-v", &mount, &self.image, "sleep", "infinity",
        ])
        .map(drop)
    }

    fn stop(&self) {
        let _ = self.run(&["rm", "-f", "-t", "0", "--ignore", &self.helper]);
    }

    fn exec(&self, script: &str, more: &[&str], feed: Feed, take: Take) -> Result<String, String> {
        let mut args = vec!["exec", "-i", self.helper.as_str(), "bash", "-c", script, "_"];
        args.extend(more);
        let mut child = (self.podman)(&args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|error| format!("podman did not start: {error}"))?;
        let (stdin, stdout, mut stderr) = (child.stdin.take().expect("piped"), child.stdout.take().expect("piped"), child.stderr.take().expect("piped"));
        let said = std::thread::spawn(move || {
            let mut said = Vec::new();
            let _ = stderr.read_to_end(&mut said);
            String::from_utf8_lossy(&said).into_owned()
        });
        // Every script reads all of its input before it answers, so one after the other is safe.
        let mut out = BufWriter::with_capacity(1 << 16, stdin);
        let mut done = feed(&mut out).and_then(|()| out.flush().map_err(|error| error.to_string()));
        drop(out);
        if done.is_ok() {
            done = take(&mut BufReader::with_capacity(1 << 16, stdout));
        } else {
            drop(stdout);
        }
        if done.is_err() {
            let _ = child.kill();
        }
        let status = child.wait().map_err(|error| error.to_string())?;
        let said = said.join().unwrap_or_default();
        // The VM's own words first: a full disk there reads as a broken pipe here.
        if !status.success() && !said.trim().is_empty() {
            return Err(vm_said(&said));
        }
        done?;
        if status.success() { Ok(said) } else { Err("The VM stopped the copy.".into()) }
    }

    fn ask(&self, script: &str, input: &[u8]) -> Result<(Vec<u8>, String), String> {
        let mut out = Vec::new();
        let said = self.exec(
            script,
            &[],
            &mut |to| to.write_all(input).map_err(|error| error.to_string()),
            &mut |from| from.read_to_end(&mut out).map(drop).map_err(|error| error.to_string()),
        )?;
        Ok((out, said))
    }

    /// Follows the copy; `changed` is set on each change. Ends with the helper.
    fn watch(&self, changed: Arc<AtomicBool>) -> Result<Child, String> {
        let mut child = (self.podman)(&["exec", &self.helper, "bash", "-c", WATCH]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().map_err(|error| format!("podman did not start: {error}"))?;
        let stdout = child.stdout.take().expect("piped");
        std::thread::spawn(move || {
            for _ in BufReader::new(stdout).lines().map_while(Result::ok) {
                changed.store(true, Ordering::SeqCst);
            }
        });
        Ok(child)
    }
}

fn vm_said(said: &str) -> String {
    if said.contains("No space left") {
        return disk_full(Side::Vm);
    }
    let line = said.lines().map(str::trim).rfind(|line| !line.is_empty()).unwrap_or("no reason given");
    format!("The Linux VM refused the copy: {line}")
}

fn nul_list(paths: &[String]) -> Vec<u8> {
    paths.iter().flat_map(|path| path.bytes().chain([0])).collect()
}

/// [`LIST`]'s answer. Without its closing row it was cut off, and a short list would read as
/// deletes.
fn read_list(out: &[u8]) -> Result<Tree, String> {
    let text = String::from_utf8_lossy(out);
    let mut tree = Tree::new();
    let mut parts = text.split('\0');
    while let (Some(row), Some(link)) = (parts.next(), parts.next()) {
        if row == "end" {
            return Ok(tree);
        }
        let mut fields = row.splitn(4, ' ');
        let (Some(kind), Some(size), Some(time), Some(path)) = (fields.next(), fields.next(), fields.next(), fields.next()) else { break };
        let kind = match kind {
            "f" => Kind::File,
            "d" => Kind::Dir,
            "l" => Kind::Link(link.to_string()),
            _ => continue, // a socket or a pipe has no content to copy
        };
        let size = if kind == Kind::File { size.parse().map_err(|_| "The VM's list can't be read.")? } else { 0 };
        tree.insert(path.to_string(), Entry { kind, size, time: nanos(time).unwrap_or(0), hash: None });
    }
    Err("The VM's list of files was cut off.".into())
}

impl Remote for PodmanVm {
    fn list(&self) -> Result<Tree, String> {
        let (out, said) = self.ask(LIST, b"")?;
        // A file that went while it was listed is a delete; anything else leaves the list short.
        if let Some(line) = said.lines().find(|line| line.starts_with("find:") && !line.contains("No such file")) {
            return Err(vm_said(line));
        }
        read_list(&out)
    }

    fn hashes(&self, paths: &[String]) -> Result<BTreeMap<String, String>, String> {
        let (out, _) = self.ask(HASH, &nul_list(paths))?;
        Ok(String::from_utf8_lossy(&out).split('\0').filter_map(|row| row.split_once("  ")).map(|(hash, path)| (path.to_string(), hash.to_string())).collect())
    }

    fn place(&self, feed: Feed) -> Result<BTreeSet<String>, String> {
        let mut out = Vec::new();
        self.exec(UNPACK, &[PLACE], feed, &mut |from| from.read_to_end(&mut out).map(drop).map_err(|error| error.to_string()))?;
        Ok(String::from_utf8_lossy(&out).split('\0').filter(|path| !path.is_empty()).map(String::from).collect())
    }

    fn fetch(&self, paths: &[String], take: Take) -> Result<(), String> {
        self.exec(FETCH, &[], &mut |to| to.write_all(&nul_list(paths)).map_err(|error| error.to_string()), take).map(drop)
    }

    fn free(&self) -> Result<u64, String> {
        let (out, _) = self.ask(FREE, b"")?;
        // Unknown: the copy's own error then stands.
        Ok(String::from_utf8_lossy(&out).trim().parse().unwrap_or(u64::MAX))
    }
}

// ── a synced folder's thread ────────────────────────────────────────────────

/// A burst of saves is one round: this long without a change ends it.
const PAUSE: Duration = Duration::from_millis(200);
const BURST: Duration = Duration::from_secs(2);
const LOOK: Duration = Duration::from_secs(10);
const AGAIN: Duration = Duration::from_secs(30);
/// How long a container that starts waits for the newest saves.
const CATCH_UP: Duration = Duration::from_secs(30);
/// The project name of the volumes in the chat's list.
const PROJECT: &str = "sync";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spec {
    pub id: String,
    pub chat: String,
    pub root: PathBuf,
    /// The volume's name in its project, and in the engine.
    pub name: String,
    pub volume: String,
}

#[derive(Debug, Default)]
struct State {
    paused: bool,
    stop: bool,
    ended: bool,
    /// The first copy arrived whole.
    filled: bool,
    copying: bool,
    /// Someone waits for a round: it may wake the VM.
    asked: u64,
    answered: u64,
    /// Saves on the PC that wait until a container uses the copy.
    behind: bool,
    error: String,
    report: Report,
    users: Vec<String>,
}

pub struct Synced {
    spec: Spec,
    state: Mutex<State>,
    turned: Condvar,
}

impl Synced {
    fn new(spec: Spec, paused: bool, filled: bool) -> Arc<Synced> {
        Arc::new(Synced { spec, state: Mutex::new(State { paused, filled, ..State::default() }), turned: Condvar::new() })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poison| poison.into_inner())
    }

    fn change(&self, with: impl FnOnce(&mut State)) {
        with(&mut self.state());
        self.turned.notify_all();
    }

    /// Asks for a round and waits for its end; Err says why it failed.
    fn catch_up(&self, wait: Option<Duration>) -> Result<(), String> {
        let end = wait.map(|wait| Instant::now() + wait);
        let mut state = self.state();
        state.asked += 1;
        let mine = state.asked;
        while state.answered < mine {
            if state.ended || state.stop || state.paused {
                return Err("This folder's sync is off.".into());
            }
            let left = end.map_or(Duration::from_secs(1), |end| end.saturating_duration_since(Instant::now()));
            if left.is_zero() {
                return Err("The newest saves are still on their way.".into());
            }
            state = self.turned.wait_timeout(state, left).unwrap_or_else(|poison| poison.into_inner()).0;
        }
        if state.error.is_empty() { Ok(()) } else { Err(state.error.clone()) }
    }
}

fn folder() -> PathBuf {
    crate::app_data_dir().join("sandbox-sync")
}

fn list_file(id: &str) -> PathBuf {
    folder().join(format!("{id}.list"))
}

fn save_spec(sync: &Synced) -> Result<(), String> {
    let (paused, filled) = {
        let state = sync.state();
        (state.paused, state.filled)
    };
    let spec = &sync.spec;
    let text = json!({"chat": spec.chat, "folder": spec.root.to_string_lossy(), "name": spec.name, "volume": spec.volume, "paused": paused, "filled": filled}).to_string();
    let (file, fresh) = (folder().join(format!("{}.json", spec.id)), folder().join(format!("{}.json.new", spec.id)));
    fs::create_dir_all(folder()).and_then(|()| fs::write(&fresh, text)).and_then(|()| fs::rename(&fresh, &file)).map_err(|error| format!("The synced folder can't be saved: {error}"))
}

fn load_specs() -> Vec<Arc<Synced>> {
    let files = fs::read_dir(folder()).into_iter().flatten().flatten().map(|entry| entry.path());
    files
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .filter_map(|path| {
            let saved: Value = serde_json::from_str(&fs::read_to_string(&path).ok()?).ok()?;
            let text = |key: &str| saved[key].as_str().map(String::from);
            let spec = Spec { id: path.file_stem()?.to_str()?.to_string(), chat: text("chat")?, root: PathBuf::from(text("folder")?), name: text("name")?, volume: text("volume")? };
            Some(Synced::new(spec, saved["paused"] == true, saved["filled"] == true))
        })
        .collect()
}

/// The synced folders by id. The first look starts the saved ones again.
fn syncs() -> MutexGuard<'static, BTreeMap<String, Arc<Synced>>> {
    static SYNCS: LazyLock<Mutex<BTreeMap<String, Arc<Synced>>>> = LazyLock::new(|| {
        // A unit test never starts this install's own syncs.
        let saved = if cfg!(test) { Vec::new() } else { load_specs() };
        saved.iter().for_each(begin);
        Mutex::new(saved.into_iter().map(|sync| (sync.spec.id.clone(), sync)).collect())
    });
    SYNCS.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// Goes on with the folders synced before Ducky closed.
pub fn resume() {
    drop(syncs());
}

fn begin(sync: &Arc<Synced>) {
    let own = Arc::clone(sync);
    if std::thread::Builder::new().name("sandbox-sync".into()).spawn(move || run(&own)).is_err() {
        sync.change(|state| {
            state.ended = true;
            state.error = "This PC has no room for another thread.".into();
        });
    }
}

/// What this PC's disk can hold, tried once for the links.
fn pc_rules() -> PcRules {
    static CAN_LINK: LazyLock<bool> = LazyLock::new(|| {
        let name = format!("ducky-link-{}", crate::api::uuid4());
        let made = make_link(&std::env::temp_dir(), &name, "nothing").is_ok();
        let _ = fs::remove_file(std::env::temp_dir().join(name));
        made
    });
    PcRules { folds_case: cfg!(any(windows, target_os = "macos")), windows_names: cfg!(windows), can_link: *CAN_LINK }
}

/// Does anything of the chat run in the VM? Read from the rows Ducky already has: a look
/// never wakes the VM or starts a program.
fn chat_runs(chat: &str) -> bool {
    inventory::shared().is_some_and(|inv| inv.snapshots().iter().flat_map(|snapshot| &snapshot.rows).any(|row| row.owner_chat == chat && row.state == "running" && row.kind != "sandbox"))
}

fn helper_name(spec: &Spec) -> String {
    format!("ducky-box-sync-{}", spec.id)
}

/// Every container made with the copy, the helper left out, each with 'is running'. None:
/// the engine didn't answer.
fn users_of(spec: &Spec) -> Option<Vec<(String, bool)>> {
    let io = super::panel::podman_io(&vm::machine_of(&spec.chat))?;
    let filter = format!("volume={}", spec.volume);
    let out = (io.podman)(&["ps", "-a", "--filter", &filter, "--format", "{{.Names}} {{.State}}"]).stdin(Stdio::null()).output().ok().filter(|out| out.status.success())?;
    let helper = helper_name(spec);
    let said = String::from_utf8_lossy(&out.stdout);
    Some(said.lines().filter_map(|line| line.trim().split_once(' ')).filter(|(name, _)| *name != helper).map(|(name, state)| (name.to_string(), state.eq_ignore_ascii_case("running"))).collect())
}

fn connect(spec: &Spec) -> Result<PodmanVm, String> {
    let machine = vm::machine_of(&spec.chat);
    let engine = vm::vm_of(&machine);
    engine.wake().map_err(|error| error.to_string())?;
    let image = match vm::image::ensure_box_image(&*engine)? {
        vm::image::BoxImage::Ready(tag) => tag,
        vm::image::BoxImage::SettingUp => return Err("The Linux VM is still being set up.".into()),
    };
    let io = super::panel::podman_io(&machine).ok_or("The Linux VM isn't running.")?;
    Ok(PodmanVm { podman: io.podman, helper: helper_name(spec), volume: spec.volume.clone(), image, chat: spec.chat.clone() })
}

fn end_child(child: &mut Option<Child>) {
    if let Some(mut child) = child.take() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

fn run(sync: &Arc<Synced>) {
    let spec = &sync.spec;
    let ended = follow(sync);
    // The helper goes with the thread (another Ducky's stays); the volume and both folders
    // are kept. It goes before `ended`: a removal then deletes the volume.
    if ended.is_ok() {
        if let Some(io) = super::panel::podman_io(&vm::machine_of(&spec.chat)) {
            let _ = (io.podman)(&["rm", "-f", "-t", "0", "--ignore", &helper_name(spec)]).stdin(Stdio::null()).output();
        }
    }
    sync.change(|state| {
        state.ended = true;
        state.copying = false;
        if let Err(error) = ended {
            state.error = error;
        }
    });
}

fn follow(sync: &Arc<Synced>) -> Result<(), String> {
    let spec = &sync.spec;
    fs::create_dir_all(folder()).map_err(|error| error.to_string())?;
    // Two Duckys on one data folder: one of them syncs. `read`: Windows locks no file opened
    // for appending only.
    let lock = fs::OpenOptions::new().create(true).append(true).read(true).open(folder().join(format!("{}.lock", spec.id))).map_err(|error| error.to_string())?;
    if lock.try_lock().is_err() {
        return Err("Another running Ducky keeps this folder in sync.".into());
    }
    let mut list = AgreedList::open(list_file(&spec.id))?;
    let mut notice = Notice::open(&spec.root);
    let mut remote: Option<PodmanVm> = None;
    let mut watcher: Option<Child> = None;
    let vm_changed = Arc::new(AtomicBool::new(false));
    let mut dirty = true; // on a restart, compare first
    let mut looked: Option<Instant> = None;
    let mut used = false;
    let mut helper_up = false;
    let mut not_before = Instant::now();
    loop {
        let (stop, paused, filled, asked, answered) = {
            let state = sync.state();
            (state.stop, state.paused, state.filled, state.asked, state.answered)
        };
        if stop {
            end_child(&mut watcher);
            return Ok(());
        }
        if paused {
            end_child(&mut watcher);
            if let Some(vm) = remote.as_ref().filter(|_| helper_up) {
                vm.stop();
            }
            helper_up = false;
            dirty = true;
            let state = sync.state();
            if state.paused && !state.stop {
                drop(sync.turned.wait_timeout(state, Duration::from_secs(60)));
            }
            continue;
        }
        // Who uses the copy; asked only while something of the chat runs.
        if looked.is_none_or(|at| at.elapsed() >= LOOK) {
            looked = Some(Instant::now());
            if !chat_runs(&spec.chat) {
                used = false; // who is stopped still counts as a user, so the names stay
            } else if let Some(users) = users_of(spec) {
                used = users.iter().any(|(_, running)| *running);
                sync.change(|state| state.users = users.into_iter().map(|(name, _)| name).collect());
            }
            if !used {
                end_child(&mut watcher);
                if let Some(vm) = remote.as_ref().filter(|_| helper_up) {
                    vm.stop();
                }
                helper_up = false;
            }
        }
        if vm_changed.swap(false, Ordering::SeqCst) {
            dirty = true;
        }
        let wanted = asked > answered;
        if wanted || dirty && (used || !filled) && Instant::now() >= not_before {
            sync.change(|state| state.copying = true);
            let done = {
                let _awake = vm::vm_of(&vm::machine_of(&spec.chat)).engine().hold();
                match remote.take().map_or_else(|| connect(spec), Ok) {
                    Ok(vm) => {
                        helper_up = true;
                        let done = vm.start().and_then(|()| round(&spec.root, &vm, &mut list, pc_rules(), &|| image_archive::disk_free(&spec.root)));
                        remote = Some(vm);
                        done
                    }
                    Err(error) => Err(error),
                }
            };
            let again = match &done {
                Ok(report) => !report.left.is_empty(),
                Err(_) => true,
            };
            dirty = again;
            not_before = Instant::now() + if again { AGAIN } else { Duration::ZERO };
            let first = done.is_ok() && !again && !filled;
            sync.change(|state| {
                state.copying = false;
                state.answered = asked;
                state.behind = again;
                match done {
                    Ok(report) => {
                        state.filled |= first;
                        state.error.clear();
                        state.report = report;
                    }
                    Err(error) => {
                        state.error = error;
                        remote = None; // made new: the VM may have been restarted
                    }
                }
            });
            if first {
                save_spec(sync)?;
            }
            looked = None; // the helper goes again when nobody uses the copy
        }
        if used && watcher.as_mut().is_none_or(|child| !matches!(child.try_wait(), Ok(None))) {
            end_child(&mut watcher);
            if let Some(vm) = &remote {
                watcher = vm.start().and_then(|()| vm.watch(Arc::clone(&vm_changed))).ok();
                dirty |= watcher.is_some(); // what changed while nobody watched
            }
        }
        if notice.wait(Duration::from_secs(1)) {
            let began = Instant::now();
            while began.elapsed() < BURST && notice.wait(PAUSE) {}
            dirty = true;
            not_before = not_before.min(Instant::now() + Duration::from_secs(1));
            if !used {
                sync.change(|state| state.behind = true);
            }
        }
    }
}

/// Tells that something under a folder changed.
#[cfg(windows)]
struct Notice {
    root: PathBuf,
    handle: windows_sys::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
impl Notice {
    fn open(root: &Path) -> Notice {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::Storage::FileSystem::{
            FindFirstChangeNotificationW, FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE,
        };
        let wide: Vec<u16> = root.as_os_str().encode_wide().chain([0]).collect();
        let filter = FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_DIR_NAME | FILE_NOTIFY_CHANGE_SIZE | FILE_NOTIFY_CHANGE_LAST_WRITE;
        // SAFETY: `wide` is a NUL-terminated path that outlives the call.
        let handle = unsafe { FindFirstChangeNotificationW(wide.as_ptr(), 1, filter) };
        Notice { root: root.to_path_buf(), handle: if handle == INVALID_HANDLE_VALUE { std::ptr::null_mut() } else { handle } }
    }

    /// True when something changed within `time`. A broken notice is opened again and counts
    /// as a change.
    fn wait(&mut self, time: Duration) -> bool {
        use windows_sys::Win32::Foundation::WAIT_TIMEOUT;
        use windows_sys::Win32::Storage::FileSystem::FindNextChangeNotification;
        use windows_sys::Win32::System::Threading::WaitForSingleObject;
        if self.handle.is_null() {
            std::thread::sleep(time.max(Duration::from_secs(1)));
            *self = Notice::open(&self.root);
            return !self.handle.is_null();
        }
        // SAFETY: the handle is open until drop.
        match unsafe { WaitForSingleObject(self.handle, time.as_millis() as u32) } {
            WAIT_TIMEOUT => false,
            // SAFETY: as above.
            0 if unsafe { FindNextChangeNotification(self.handle) } != 0 => true,
            _ => {
                *self = Notice::open(&self.root);
                true
            }
        }
    }
}

#[cfg(windows)]
impl Drop for Notice {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            // SAFETY: opened by FindFirstChangeNotificationW, closed once.
            unsafe { windows_sys::Win32::Storage::FileSystem::FindCloseChangeNotification(self.handle) };
        }
    }
}

// ponytail: no tree-wide notice without a new crate, so elsewhere the folder is listed again;
// a slow listing waits longer before the next. inotify when Linux folders get this big.
#[cfg(not(windows))]
struct Notice {
    root: PathBuf,
    seen: Tree,
    next: Instant,
}

#[cfg(not(windows))]
impl Notice {
    fn open(root: &Path) -> Notice {
        Notice { root: root.to_path_buf(), seen: Tree::new(), next: Instant::now() }
    }

    fn wait(&mut self, time: Duration) -> bool {
        std::thread::sleep(time);
        if Instant::now() < self.next {
            return false;
        }
        let began = Instant::now();
        let now = list_pc(&self.root, &Ignore::default()).unwrap_or_default();
        self.next = Instant::now() + (began.elapsed() * 20).max(Duration::from_secs(1));
        let changed = now != self.seen;
        self.seen = now;
        changed
    }
}

// ── what containers mount ──

/// The volume and the path in it that hold `path`'s copy, for `vm::mounts::synced`. None: the
/// folder isn't synced, or its copy can't be used, so the bind stays as it is.
///
/// It waits: for the whole first copy, as a container must never start on half a folder, and
/// for the newest saves for a moment. Blocking: call it from `spawn_blocking`.
pub fn copy_of(path: &Path) -> Option<(String, String)> {
    let sync = syncs().values().find(|sync| paths::is_inside(path, &sync.spec.root)).cloned()?;
    let at = paths::resolved(path);
    // A volume mounts folders only; one file is bound from the PC as before.
    if !at.is_dir() {
        return None;
    }
    let rel = at.strip_prefix(&sync.spec.root).ok()?.to_string_lossy().replace('\\', "/");
    let ignore = fs::read_to_string(sync.spec.root.join(IGNORE_FILE)).ok().and_then(|text| Ignore::parse(&text).ok()).unwrap_or_default();
    if !rel.is_empty() && ignore.ignores(&rel) {
        return None; // left out of the copy
    }
    let filled = sync.state().filled;
    let _ = sync.catch_up(filled.then_some(CATCH_UP));
    let ready = sync.state().filled;
    ready.then(|| (sync.spec.volume.clone(), if rel.is_empty() { "files".into() } else { format!("files/{rel}") }))
}

/// A synced folder with no thread and no VM: a test plays its rounds with [`Synced::finish`].
#[cfg(test)]
pub(crate) fn synced_for_test(root: &Path, filled: bool) -> Arc<Synced> {
    let root = paths::resolved(root);
    let id = crate::api::uuid4();
    let sync = Synced::new(Spec { id: id.clone(), chat: "chat-1".into(), root, name: "web".into(), volume: format!("vol-{id}") }, false, filled);
    syncs().insert(id, Arc::clone(&sync));
    sync
}

#[cfg(test)]
impl Synced {
    pub(crate) fn volume(&self) -> &str {
        &self.spec.volume
    }

    pub(crate) fn is_asked(&self) -> bool {
        let state = self.state();
        state.asked > state.answered
    }

    /// A round ended: well, or with `error`.
    pub(crate) fn finish(&self, error: &str) {
        self.change(|state| {
            state.answered = state.asked;
            state.filled |= error.is_empty();
            state.error = error.into();
        });
    }
}

// ── the tab ─────────────────────────────────────────────────────────────────

fn sync_row(sync: &Synced) -> Value {
    let state = sync.state();
    let word = if state.paused {
        "paused"
    } else if state.copying || !state.filled && state.error.is_empty() {
        "copying"
    } else if !state.error.is_empty() || !state.report.problems.is_empty() {
        "problem"
    } else {
        "watching"
    };
    let base = paths::sandbox_dir_in_place(&sync.spec.chat).map(|dir| paths::resolved(&dir)).unwrap_or_default();
    let folder = sync.spec.root.strip_prefix(&base).unwrap_or(&sync.spec.root).to_string_lossy().replace('\\', "/");
    let mut problems = state.report.problems.clone();
    if !state.error.is_empty() {
        problems.insert(0, state.error.clone());
    }
    json!({
        "id": sync.spec.id, "chat_id": sync.spec.chat, "folder": folder,
        "name": sync.spec.root.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default(),
        "files": state.report.files, "links": state.report.links, "bytes": state.report.bytes,
        "state": word, "behind": state.behind, "problems": problems, "conflicts": state.report.conflicts, "used_by": state.users,
    })
}

fn bad(error: impl Into<String>) -> Value {
    refusal("invalid", error.into(), None)
}

/// The folder a call names, inside its chat's sandbox.
fn inside(chat: &str, folder: &str) -> Result<PathBuf, String> {
    let base = paths::resolved(&paths::sandbox_dir_in_place(chat)?);
    let at = paths::resolved(&base.join(folder.trim()));
    if folder.trim().is_empty() || at == base || !paths::is_inside(&at, &base) {
        return Err("Pick a folder inside this chat's sandbox.".into());
    }
    Ok(at)
}

fn add(chat: &str, folder: &str) -> Result<Arc<Synced>, String> {
    let root = inside(chat, folder)?;
    if !root.is_dir() {
        return Err(format!("There is no folder {folder} in this sandbox."));
    }
    let mut all = syncs();
    if let Some(other) = all.values().find(|other| paths::is_inside(&root, &other.spec.root) || paths::is_inside(&other.spec.root, &root)) {
        return Err(format!("{} is synced already.", other.spec.root.display()));
    }
    let id = hex(&Sha256::digest(paths::norm(&root).to_string_lossy().as_bytes())[..6]);
    let plain: String = root.file_name().map(|name| name.to_string_lossy().to_lowercase()).unwrap_or_default().chars().filter(char::is_ascii_alphanumeric).take(30).collect();
    let name = format!("{}{id}", if plain.is_empty() { plain } else { plain + "-" });
    let made = containers::live_volumes()?.declare(chat, PROJECT, VolumeKind::Volume, &json!({(name.as_str()): null}), paths::now() as u64)?;
    let volume = made.get(&name).cloned().ok_or("The volume has no name.")?;
    // A list left by an earlier sync of this folder speaks of another copy.
    let _ = fs::remove_file(list_file(&id));
    let sync = Synced::new(Spec { id: id.clone(), chat: chat.into(), root, name, volume }, false, false);
    save_spec(&sync)?;
    begin(&sync);
    all.insert(id, Arc::clone(&sync));
    Ok(sync)
}

struct Removal;

impl VolumeEngine for Removal {
    fn available(&self) -> bool {
        !vm::engine::every_started().is_empty()
    }

    fn remove(&self, engine_name: &str) -> Result<(), String> {
        use super::backup::VolumeIo;
        super::panel::podman_io(&vm::machine_with(engine_name)).ok_or("The Linux VM isn't running.")?.remove(engine_name)
    }
}

/// Ends the sync. The PC's files stay; the copy goes unless it still holds something: a
/// container made with it, or a change that couldn't be brought to the PC.
fn remove(sync: &Arc<Synced>) -> Value {
    let filled = sync.state().filled;
    let last = if filled { sync.catch_up(None) } else { Ok(()) };
    let left = !sync.state().report.left.is_empty();
    sync.change(|state| state.stop = true);
    let mut state = sync.state();
    while !state.ended {
        state = sync.turned.wait_timeout(state, Duration::from_secs(1)).unwrap_or_else(|poison| poison.into_inner()).0;
    }
    drop(state);
    let spec = &sync.spec;
    syncs().remove(&spec.id);
    for ext in ["json", "list", "lock"] {
        let _ = fs::remove_file(folder().join(format!("{}.{ext}", spec.id)));
    }
    let kept = match last {
        Err(why) if filled => Some(why),
        _ if left => Some("some files were in use".to_string()),
        _ => containers::live_volumes()
            .and_then(|vols| {
                let now = paths::now() as u64;
                let asked = vols.request_delete(Actor::LocalPerson, &spec.chat, PROJECT, &spec.name, now)?;
                vols.confirm_delete(Actor::LocalPerson, &spec.chat, &asked.token, &Removal, now)
            })
            .err(),
    };
    match kept {
        None => json!({"ok": true, "removed": true}),
        Some(why) => json!({"ok": true, "removed": true, "kept_volume": spec.volume, "kept_because": why}),
    }
}

/// 'Keep mine' drops the saved second version, 'Keep theirs' puts it in the file's place.
/// The next round brings the choice to the VM.
fn settle(chat: &str, named: &str, theirs: bool) -> Result<(), String> {
    let at = inside(chat, named)?;
    let sync = syncs().values().find(|sync| at.starts_with(&sync.spec.root)).cloned().ok_or("This file is in no synced folder.")?;
    let path = at.strip_prefix(&sync.spec.root).map_err(|error| error.to_string())?.to_string_lossy().replace('\\', "/");
    let file = conflict_of(&path).ok_or("This is not a saved second version.")?;
    if !at.is_file() || !parents_real(&sync.spec.root, &path, false) {
        return Err("This second version is gone already.".into());
    }
    let done = if theirs { fs::rename(&at, sync.spec.root.join(file)) } else { fs::remove_file(&at) };
    done.map_err(|error| format!("The file can't be changed: {error}"))?;
    sync.change(|state| state.report.conflicts.retain(|other| *other != path));
    Ok(())
}

fn answer(args: &Fields) -> Value {
    let text = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or_default().trim().to_string();
    let (action, folder, chat) = (text("action"), text("folder"), text("chat_id"));
    let rows = || {
        let all: Vec<Arc<Synced>> = syncs().values().filter(|sync| chat.is_empty() || sync.spec.chat == chat).cloned().collect();
        json!({"ok": true, "folders": all.iter().map(|sync| sync_row(sync)).collect::<Vec<_>>()})
    };
    if matches!(action.as_str(), "" | "list") {
        return rows();
    }
    if chat.is_empty() {
        return bad("Open a chat's sandbox first.");
    }
    let done = match action.as_str() {
        "add" => add(&chat, &folder).map(drop),
        "keep_mine" => settle(&chat, &folder, false),
        "keep_theirs" => settle(&chat, &folder, true),
        "pause" | "resume" | "remove" => {
            let found = inside(&chat, &folder).ok().and_then(|at| syncs().values().find(|sync| sync.spec.chat == chat && sync.spec.root == at).cloned());
            let Some(sync) = found else { return refusal("not_found", format!("{folder} is not synced."), None) };
            if action == "remove" {
                return remove(&sync);
            }
            sync.change(|state| state.paused = action == "pause");
            save_spec(&sync)
        }
        _ => Err(format!("Not a sync action: {action}")),
    };
    match done {
        Ok(()) => rows(),
        Err(error) => bad(error),
    }
}

/// The tab's calls; `name` is the panel method. `sandbox_sync(action, folder, chat_id)`:
/// `list`, `add`, `pause`, `resume`, `remove`, and for one saved second version (its path in
/// `folder`) `keep_mine` or `keep_theirs`. Each answers `{ok, folders}` but `remove`.
pub async fn tab(_api: Arc<Api>, name: &'static str, args: Fields) -> Value {
    if name != "sandbox_sync" {
        return unsupported(name);
    }
    tokio::task::spawn_blocking(move || answer(&args)).await.unwrap_or_else(|error| refusal("disconnected", format!("The sync stopped: {error}"), None))
}

#[cfg(test)]
mod tests {
    use super::*;

    const WINDOWS: PcRules = PcRules { folds_case: true, windows_names: true, can_link: false };
    const LINUX: PcRules = PcRules { folds_case: false, windows_names: false, can_link: true };

    /// A file whose hash is its text and whose time is given.
    fn file(text: &str, time: i64) -> Entry {
        Entry { kind: Kind::File, size: text.len() as u64, time, hash: Some(text.into()) }
    }

    fn other(kind: Kind) -> Entry {
        Entry { kind, size: 0, time: 0, hash: None }
    }

    fn tree(rows: &[(&str, Entry)]) -> Tree {
        rows.iter().map(|(path, entry)| (path.to_string(), entry.clone())).collect()
    }

    /// The agreed list of a round that ended with both sides like `tree`.
    fn agreed(tree: &Tree) -> AgreedTree {
        tree.iter().map(|(path, e)| (path.clone(), Agreed { kind: e.kind.clone(), size: e.size, pc_time: e.time, vm_time: e.time, hash: e.hash.clone() })).collect()
    }

    fn run(pc: &Tree, vm: &Tree, old: &AgreedTree) -> Round {
        plan(pc, vm, old, &Ignore::default(), WINDOWS)
    }

    #[test]
    fn each_kind_of_change_has_one_action() {
        let base = tree(&[("keep", file("k", 1)), ("x", file("old", 1))]);
        let old = agreed(&base);
        let with = |entry: Option<Entry>| {
            let mut tree = base.clone();
            match entry {
                Some(entry) => tree.insert("x".into(), entry),
                None => tree.remove("x"),
            };
            tree
        };
        let (same, edited, gone) = (with(Some(file("old", 1))), with(Some(file("newer", 2))), with(None));
        let x = || "x".to_string();
        for (pc, vm, want) in [
            (&same, &same, None),
            (&edited, &same, Some(Action::ToVm(x()))),
            (&same, &edited, Some(Action::ToPc(x()))),
            (&gone, &same, Some(Action::DeleteVm(x()))),
            (&same, &gone, Some(Action::DeletePc(x()))),
            (&edited, &gone, Some(Action::ToVm(x()))),
            (&gone, &edited, Some(Action::ToPc(x()))),
            (&gone, &gone, Some(Action::Forget(x()))),
            (&edited, &edited, Some(Action::Agree(x()))),
        ] {
            assert_eq!(run(pc, vm, &old), Round { actions: want.into_iter().collect(), problems: vec![] });
        }
        // New on one side only.
        let mut more = base.clone();
        more.insert("new".into(), file("n", 1));
        assert_eq!(run(&more, &base, &old).actions, [Action::ToVm("new".into())]);
        assert_eq!(run(&base, &more, &old).actions, [Action::ToPc("new".into())]);
    }

    #[test]
    fn both_changed_keeps_both() {
        let old = agreed(&tree(&[("a.txt", file("old", 1))]));
        let pc = tree(&[("a.txt", file("mine", 2))]);
        let mut vm = tree(&[("a.txt", file("theirs", 2))]);
        assert_eq!(run(&pc, &vm, &old).actions, [Action::Conflict { path: "a.txt".into(), saved_as: "a.txt.conflict".into() }]);
        // An earlier conflict file is never written over, in whatever case it is spelled.
        vm.insert("A.TXT.conflict".into(), file("earlier", 1));
        assert!(run(&pc, &vm, &old).actions.contains(&Action::Conflict { path: "a.txt".into(), saved_as: "a.txt.conflict-2".into() }));
    }

    #[test]
    fn a_touched_file_is_read_and_then_not_copied() {
        let old = agreed(&tree(&[("a", file("text", 1)), ("b", file("text", 1))]));
        let mut pc = tree(&[("a", file("text", 9)), ("b", file("text", 1))]);
        let vm = tree(&[("a", file("text", 1)), ("b", file("text", 1))]);
        assert_eq!(to_hash(&pc, &vm, &old, &Ignore::default()), (vec!["a".to_string()], vec![]));
        assert_eq!(run(&pc, &vm, &old).actions, [Action::Agree("a".into())]);
        pc.get_mut("a").unwrap().hash = Some("TEXT".into());
        assert_eq!(run(&pc, &vm, &old).actions, [Action::ToVm("a".into())]);
        // With no agreed list, equal sizes are compared by content on both sides.
        let both = (vec!["a".to_string(), "b".to_string()], vec!["a".to_string(), "b".to_string()]);
        assert_eq!(to_hash(&pc, &vm, &AgreedTree::new(), &Ignore::default()), both);
    }

    #[test]
    fn case_twins_are_reported() {
        let base = tree(&[("Readme", file("r", 1)), ("src", other(Kind::Dir))]);
        let old = agreed(&base);
        let mut vm = base.clone();
        vm.insert("README".into(), file("R", 2));
        vm.insert("ok".into(), file("o", 2));
        vm.insert("Src".into(), other(Kind::Dir));
        vm.insert("Src/a".into(), file("a", 2));
        let round = run(&base, &vm, &old);
        assert_eq!(round.actions, [Action::ToPc("ok".into())], "the rest goes on");
        let named: Vec<_> = round.problems.iter().map(|p| (p.trouble, p.paths.join(" "))).collect();
        assert_eq!(named, [(Trouble::CaseTwins, "README Readme".to_string()), (Trouble::CaseTwins, "Src src".to_string())]);
        assert!(round.problems[0].text().contains("README, Readme"));
        assert!(plan(&base, &vm, &old, &Ignore::default(), LINUX).problems.is_empty());
        // Renaming only the case is no clash: the old name goes first.
        let renamed = tree(&[("readme", file("r", 1)), ("src", other(Kind::Dir))]);
        assert_eq!(run(&base, &renamed, &old), Round { actions: vec![Action::DeletePc("Readme".into()), Action::ToPc("readme".into())], problems: vec![] });
    }

    #[test]
    fn a_newly_ignored_file_stays_on_the_pc() {
        let base = tree(&[("app.js", file("a", 1)), ("logs", other(Kind::Dir)), ("logs/1.log", file("l", 1)), ("logs/2.log", file("m", 1))]);
        let mut old = agreed(&base);
        let ignore = Ignore::parse("logs\n").unwrap();
        let mut vm = base.clone();
        vm.insert("logs/2.log".into(), file("edited in the container", 2));
        let round = plan(&base, &vm, &old, &ignore, WINDOWS);
        let name = |text: &str| text.to_string();
        assert_eq!(round.actions, [Action::DropVm(name("logs/1.log")), Action::DropVm(name("logs")), Action::Forget(name("logs/2.log"))]);
        // The next round: gone from the VM and from the list, and the PC's file is left alone.
        old.retain(|path, _| !path.starts_with("logs"));
        vm.remove("logs/1.log");
        assert_eq!(plan(&base, &vm, &old, &ignore, WINDOWS), Round::default());
        // Taken out of .syncignore again, it is copied again.
        vm.retain(|path, _| !path.starts_with("logs"));
        assert!(run(&base, &vm, &old).actions.contains(&Action::ToVm(name("logs/1.log"))));
    }

    #[test]
    fn a_link_windows_refuses_is_named() {
        let base = tree(&[("a", file("a", 1))]);
        let mut vm = base.clone();
        vm.insert("bin/tool".into(), other(Kind::Link("../a".into())));
        vm.insert("new".into(), file("n", 1));
        let round = run(&base, &vm, &agreed(&base));
        assert_eq!(round.actions, [Action::ToPc("new".into())], "the sync goes on");
        assert_eq!(round.problems, [Problem { trouble: Trouble::LinkRefused, paths: vec!["bin/tool".into()] }]);
        assert!(round.problems[0].text().contains("bin/tool"));
        assert!(plan(&base, &vm, &agreed(&base), &Ignore::default(), LINUX).actions.contains(&Action::ToPc("bin/tool".into())));
    }

    #[test]
    fn a_name_windows_cannot_hold_is_named() {
        for name in ["a:b", "nul", "Com1.txt", "end.", "what?"] {
            assert!(windows_refuses(name), "{name}");
        }
        for name in ["common.txt", ".env", "com10", "a b", "nullable.rs"] {
            assert!(!windows_refuses(name), "{name}");
        }
        let base = tree(&[("a", file("a", 1))]);
        let mut vm = base.clone();
        vm.insert("a:b".into(), file("x", 1));
        let round = run(&base, &vm, &agreed(&base));
        assert_eq!((round.actions.len(), round.problems[0].trouble), (0, Trouble::BadName));
    }

    #[test]
    fn a_side_that_lists_nothing_deletes_nothing() {
        let base = tree(&[("a", file("a", 1)), ("b", file("b", 1))]);
        for (pc, vm, side) in [(&Tree::new(), &base, Side::Pc), (&base, &Tree::new(), Side::Vm)] {
            let round = run(pc, vm, &agreed(&base));
            assert_eq!((round.actions.len(), round.problems[0].trouble), (0, Trouble::SideEmpty(side)));
        }
        assert_eq!(run(&base, &Tree::new(), &AgreedTree::new()).actions.len(), 2, "the first fill");
    }

    #[test]
    fn folders_go_after_their_files_and_a_clash_stops_only_itself() {
        let base = tree(&[("d", other(Kind::Dir)), ("d/x", file("x", 1)), ("z", file("z", 1))]);
        let old = agreed(&base);
        let only_z = tree(&[("z", file("z", 1))]);
        assert_eq!(run(&only_z, &base, &old).actions, [Action::DeleteVm("d/x".into()), Action::DeleteVm("d".into())]);
        // Here `d` became a file, there a file in `d` was edited.
        let pc = tree(&[("d", file("now a file", 2)), ("z", file("zz", 2))]);
        let mut vm = base.clone();
        vm.insert("d/x".into(), file("edited", 2));
        let round = run(&pc, &vm, &old);
        assert_eq!(round.actions, [Action::ToVm("z".into())]);
        assert_eq!(round.problems, [Problem { trouble: Trouble::KindClash, paths: vec!["d".into()] }]);
    }

    /// The VM's copy in memory, with [`PLACE`]'s rules.
    #[derive(Default)]
    struct Fake {
        rows: Mutex<BTreeMap<String, (Kind, Vec<u8>, i64)>>,
        free: Option<u64>,
        /// How many files arrived, over all rounds.
        arrived: Mutex<usize>,
    }

    impl Fake {
        fn put(&self, path: &str, text: &str, time: i64) {
            self.rows.lock().unwrap().insert(path.into(), (Kind::File, text.into(), time));
        }

        fn text(&self, path: &str) -> Option<String> {
            self.rows.lock().unwrap().get(path).map(|row| String::from_utf8_lossy(&row.1).into_owned())
        }
    }

    impl Remote for Fake {
        fn list(&self) -> Result<Tree, String> {
            Ok(self.rows.lock().unwrap().iter().map(|(path, (kind, data, time))| (path.clone(), Entry { kind: kind.clone(), size: data.len() as u64, time: *time, hash: None })).collect())
        }

        fn hashes(&self, paths: &[String]) -> Result<BTreeMap<String, String>, String> {
            Ok(paths.iter().filter_map(|path| Some((path.clone(), hex(&Sha256::digest(&self.rows.lock().unwrap().get(path)?.1))))).collect())
        }

        fn place(&self, feed: Feed) -> Result<BTreeSet<String>, String> {
            let mut tar = Vec::new();
            feed(&mut tar)?;
            let (mut stage, mut steps) = (BTreeMap::new(), Vec::new());
            untar(&mut &tar[..], &mut |row, data| {
                let mut bytes = Vec::new();
                data.read_to_end(&mut bytes).unwrap();
                match row.name.strip_prefix("f/") {
                    Some(path) => drop(stage.insert(path.to_string(), (row.kind, bytes, row.time))),
                    None => steps = bytes,
                }
                Ok(())
            })?;
            let steps = String::from_utf8(steps).unwrap();
            let mut parts = steps.split_terminator('\0');
            let mut left = BTreeSet::new();
            let listed = |path: &str| self.list().unwrap().get(path).cloned();
            while let Some(step) = parts.next() {
                let (want, path) = (parts.next().unwrap(), parts.next().unwrap());
                let to = if step == "m" { parts.next().unwrap() } else { path };
                if state_word(listed(path).as_ref()) != want {
                    left.insert(path.to_string());
                    continue;
                }
                let mut rows = self.rows.lock().unwrap();
                let old = rows.remove(path);
                match step {
                    "r" => {}
                    "m" => drop(rows.insert(to.into(), old.unwrap())),
                    "d" => drop(rows.insert(path.into(), (Kind::Dir, Vec::new(), 0))),
                    _ => {
                        *self.arrived.lock().unwrap() += 1;
                        rows.insert(path.into(), stage.remove(path).unwrap());
                    }
                }
            }
            Ok(left)
        }

        fn fetch(&self, paths: &[String], take: Take) -> Result<(), String> {
            let mut tar = Vec::new();
            for path in paths {
                if let Some((kind, data, time)) = self.rows.lock().unwrap().get(path) {
                    tar_entry(&mut tar, path, kind, data.len() as u64, 0o644, *time).unwrap();
                    tar.extend(data);
                    pad(&mut tar, data.len() as u64).unwrap();
                }
            }
            tar.extend([0u8; 1024]);
            take(&mut &tar[..])
        }

        fn free(&self) -> Result<u64, String> {
            Ok(self.free.unwrap_or(u64::MAX))
        }
    }

    struct Temp(PathBuf);

    impl Temp {
        fn new(tag: &str) -> Temp {
            let dir = std::env::temp_dir().join(format!("ducky-sync-{tag}-{}", crate::api::uuid4()));
            fs::create_dir_all(dir.join("web")).unwrap();
            Temp(paths::resolved(&dir))
        }

        fn web(&self) -> PathBuf {
            self.0.join("web")
        }

        fn write(&self, path: &str, text: &str) {
            let at = self.web().join(path);
            fs::create_dir_all(at.parent().unwrap()).unwrap();
            fs::write(at, text).unwrap();
        }

        fn read(&self, path: &str) -> Option<String> {
            fs::read_to_string(self.web().join(path)).ok()
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn sync_once(temp: &Temp, vm: &Fake, list: &mut AgreedList) -> Result<Report, String> {
        round(&temp.web(), vm, list, LINUX, &|| u64::MAX)
    }

    #[test]
    fn changes_go_both_ways() {
        let (temp, vm, mut list) = (Temp::new("both"), Fake::default(), AgreedList::default());
        temp.write("src/ä file.txt", "one");
        temp.write("gone.txt", "x");
        let report = sync_once(&temp, &vm, &mut list).unwrap();
        assert_eq!((report.files, report.bytes, report.left.len()), (2, 4, 0));
        assert_eq!(vm.text("src/ä file.txt").as_deref(), Some("one"));
        // The VM edits one, makes one in a new folder and deletes one.
        vm.put("src/ä file.txt", "two!", 1_700_000_000_123_456_700);
        vm.put("new/deep.txt", "deep", 1_700_000_000_000_000_000);
        vm.rows.lock().unwrap().remove("gone.txt");
        sync_once(&temp, &vm, &mut list).unwrap();
        assert_eq!((temp.read("src/ä file.txt").as_deref(), temp.read("new/deep.txt").as_deref(), temp.read("gone.txt")), (Some("two!"), Some("deep"), None));
        sync_once(&temp, &vm, &mut list).unwrap(); // the folder `new` itself
        assert_eq!(sync_once(&temp, &vm, &mut list).unwrap().moved, 0, "both sides are the same now");
        assert!(list_pc(&temp.web(), &Ignore::default()).unwrap().keys().all(|path| !path.contains(ARRIVING)));
    }

    #[test]
    fn a_conflict_is_kept_on_both_sides() {
        let (temp, vm, mut list) = (Temp::new("conflict"), Fake::default(), AgreedList::default());
        temp.write("a.txt", "old");
        sync_once(&temp, &vm, &mut list).unwrap();
        temp.write("a.txt", "mine!");
        vm.put("a.txt", "theirs", 1_700_000_000_000_000_000);
        let report = sync_once(&temp, &vm, &mut list).unwrap();
        assert_eq!(report.conflicts, ["a.txt.conflict"]);
        for (path, text) in [("a.txt", "mine!"), ("a.txt.conflict", "theirs")] {
            assert_eq!((temp.read(path).as_deref(), vm.text(path).as_deref()), (Some(text), Some(text)));
        }
        assert_eq!(sync_once(&temp, &vm, &mut list).unwrap().moved, 0);
        assert_eq!((conflict_of("d/a.conflict-12"), conflict_of("a.conflicts"), conflict_of("d/.conflict")), (Some("d/a"), None, None));
    }

    #[test]
    fn a_stopped_sync_resumes_from_its_list() {
        let (temp, vm) = (Temp::new("resume"), Fake::default());
        let file = temp.0.join("web.list");
        for n in 0..50 {
            temp.write(&format!("f{n}.txt"), "text");
        }
        sync_once(&temp, &vm, &mut AgreedList::open(file.clone()).unwrap()).unwrap();
        assert_eq!(*vm.arrived.lock().unwrap(), 50);
        // Ducky was closed; meanwhile one file was saved and one deleted.
        temp.write("f7.txt", "saved again");
        fs::remove_file(temp.web().join("f8.txt")).unwrap();
        let mut list = AgreedList::open(file.clone()).unwrap();
        assert_eq!(list.rows.len(), 50);
        sync_once(&temp, &vm, &mut list).unwrap();
        assert_eq!(*vm.arrived.lock().unwrap(), 51, "one save copies one file");
        assert_eq!((vm.text("f7.txt").as_deref(), vm.text("f8.txt")), (Some("saved again"), None));
        assert_eq!(AgreedList::open(file.clone()).unwrap().rows, list.rows);
        // A line cut off by a crash loses that line only, and the next save repairs the file.
        let text = fs::read_to_string(&file).unwrap();
        fs::write(&file, &text[..text.len() - 4]).unwrap();
        let mut cut = AgreedList::open(file.clone()).unwrap();
        sync_once(&temp, &vm, &mut cut).unwrap();
        temp.write("f9.txt", "after the crash");
        sync_once(&temp, &vm, &mut cut).unwrap();
        assert_eq!(AgreedList::open(file).unwrap().rows, list_of(&temp, &vm));
    }

    /// What a finished round must have agreed on: every file of the VM, its times and hash aside.
    fn list_of(temp: &Temp, vm: &Fake) -> AgreedTree {
        let pc = list_pc(&temp.web(), &Ignore::default()).unwrap();
        vm.list()
            .unwrap()
            .into_iter()
            .map(|(path, entry)| {
                let hash = hash_file(&temp.web().join(&path));
                let pc_time = pc[&path].time;
                (path, Agreed { kind: entry.kind, size: entry.size, pc_time, vm_time: entry.time, hash })
            })
            .collect()
    }

    #[test]
    fn a_link_out_is_skipped() {
        assert!(leaves("a", "/etc/passwd") && leaves("a", "../x") && leaves("d/a", "../../x") && leaves("a", "C:/x"));
        assert!(!leaves("d/a", "../x") && !leaves("a", "b/../c"));
        let (temp, vm, mut list) = (Temp::new("link"), Fake::default(), AgreedList::default());
        fs::create_dir_all(temp.0.join("secret")).unwrap();
        fs::write(temp.0.join("secret/key.txt"), "key").unwrap();
        temp.write("a.txt", "a");
        // A junction on Windows needs no right; a plain link elsewhere.
        paths::tests::link_folder(&temp.0.join("secret"), &temp.web().join("out"));
        // And one made in the container that would write outside.
        vm.rows.lock().unwrap().insert("up".into(), (Kind::Link("../secret".into()), Vec::new(), 0));
        vm.put("up2", "plain", 1);
        let report = sync_once(&temp, &vm, &mut list).unwrap();
        assert_eq!(vm.text("a.txt").as_deref(), Some("a"), "the sync goes on");
        assert!(vm.rows.lock().unwrap().keys().all(|path| !path.starts_with("out")));
        assert_eq!(report.problems.len(), 2, "{:?}", report.problems);
        assert!(fs::symlink_metadata(temp.web().join("up")).is_err());
        // Nothing is ever written through a link either.
        assert!(!parents_real(&temp.web(), "out/key.txt", true));
        assert!(!remove_here(&temp.web(), "out/key.txt", look(&temp.web(), "out/key.txt").as_ref()));
        assert_eq!(fs::read_to_string(temp.0.join("secret/key.txt")).unwrap(), "key");
    }

    #[test]
    fn a_full_disk_stops_with_a_reason() {
        let temp = Temp::new("full");
        temp.write("a.txt", "text");
        let vm = Fake { free: Some(10), ..Fake::default() };
        let mut list = AgreedList::default();
        assert_eq!(sync_once(&temp, &vm, &mut list).unwrap_err(), disk_full(Side::Vm));
        assert!(vm.rows.lock().unwrap().is_empty() && list.rows.is_empty(), "nothing half copied");
        let vm = Fake::default();
        vm.put("b.txt", "from the VM", 1);
        assert_eq!(round(&temp.web(), &vm, &mut list, LINUX, &|| 10).unwrap_err(), disk_full(Side::Pc));
        assert_eq!(temp.read("b.txt"), None);
        assert_eq!(vm_said("tar: x: Cannot write: No space left on device"), disk_full(Side::Vm));
    }

    #[test]
    fn a_file_changed_since_the_listing_is_left_alone() {
        let temp = Temp::new("race");
        temp.write("a.txt", "listed");
        let listed = look(&temp.web(), "a.txt");
        temp.write("a.txt", "saved meanwhile");
        let row = TarRow { name: "a.txt".into(), kind: Kind::File, size: 3, time: 5, mode: 0o644 };
        assert_eq!(place_here(&temp.web(), "a.txt", listed.as_ref(), &row, &mut &b"new"[..]), Ok(None));
        assert!(!remove_here(&temp.web(), "a.txt", listed.as_ref()));
        assert_eq!(temp.read("a.txt").as_deref(), Some("saved meanwhile"));
    }

    #[test]
    fn a_file_cut_off_on_its_way_is_never_put_in_place() {
        let temp = Temp::new("cut");
        temp.write("a.txt", "whole");
        let seen = look(&temp.web(), "a.txt");
        let row = TarRow { name: "a.txt".into(), kind: Kind::File, size: 100, time: 5, mode: 0o644 };
        assert_eq!(place_here(&temp.web(), "a.txt", seen.as_ref(), &row, &mut &b"half"[..]), Ok(None));
        assert_eq!(temp.read("a.txt").as_deref(), Some("whole"));
        assert_eq!(fs::read_dir(temp.web()).unwrap().count(), 1, "nothing half written is left");
    }

    #[test]
    fn a_list_that_was_cut_off_is_never_read_as_deletes() {
        let out = b"f 3 1700000000.5000000000 a b.txt\0\0d 4096 1.0 dir\0\0l 5 1.0 dir/l\0../a b\0s 0 1.0 sock\0\0end\0\0";
        let tree = read_list(out).unwrap();
        assert_eq!(tree.keys().collect::<Vec<_>>(), ["a b.txt", "dir", "dir/l"]);
        assert_eq!((tree["a b.txt"].size, tree["a b.txt"].time), (3, 1_700_000_000_500_000_000));
        assert_eq!(tree["dir/l"].kind, Kind::Link("../a b".into()));
        assert!(read_list(&out[..out.len() - 5]).is_err());
        let mut tar = Vec::new();
        tar_entry(&mut tar, "a", &Kind::File, 600, 0o644, 0).unwrap();
        tar.extend([1u8; 600]);
        assert!(untar(&mut &tar[..], &mut |_, _| Ok(())).is_err());
    }

    #[test]
    fn syncignore_reads_like_dockerignore() {
        let ignore = Ignore::parse("# comment\n\n/node_modules/\n**/*.log\n!keep/me.log\ntemp?\nfile[0-9].txt\n").unwrap();
        for path in ["node_modules", "node_modules/a/b.js", "x.log", "a/b/x.log", "temp1/x", "file7.txt"] {
            assert!(ignore.ignores(path), "{path}");
        }
        for path in ["web/node_modules/a.js", "keep/me.log", "temp", "temp12", "fileA.txt", "x.logs", "# comment"] {
            assert!(!ignore.ignores(path), "{path}");
        }
        assert!(!ignore.prunes("node_modules"), "a ! line could take a part back in");
        assert!(Ignore::parse("node_modules").unwrap().prunes("node_modules"));
        assert!(Ignore::parse("ok\nbad[").unwrap_err().contains("line 2"));
    }
}
