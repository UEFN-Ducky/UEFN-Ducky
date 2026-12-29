//! Watch mode: follows a stack's folder and syncs, restarts or rebuilds its service.
//!
//! The rules are the `develop.watch` of the stack's checked copy, found through the ledger's
//! `Stack`, so a stack an agent started and one the Compose page started are read alike. One
//! thread per watched stack looks at the rules' folders; a save's many changes become one batch
//! once nothing changed for [`QUIET`]. Each service has one lane: one action at a time, and what
//! changes meanwhile is one more round. Links are never followed and every folder and file is
//! checked to lie inside the sandbox before it is read.
#![allow(clippy::disallowed_methods)] // sync code; the async calls below wrap it in spawn_blocking

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant, UNIX_EPOCH};

use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::panel::refusal;
use super::paths::norm;
use super::platform_notice;
use super::project_services::{self, Change, Input, Verb};
use super::vm::stacks::{self, project_name, Stack, Stacks};
use super::vm::{self, EngineState, JobSpec, OperationKey, OwnerKey};
use crate::api::Api;

type Fields = Map<String, Value>;

/// A batch is ready once nothing changed for this long.
const QUIET: Duration = Duration::from_millis(300);
/// Between two looks: nothing going on, and while a batch is still growing.
const IDLE_LOOK: Duration = Duration::from_millis(500);
const BUSY_LOOK: Duration = Duration::from_millis(100);
/// A look rests this many times as long as it took, so a big folder never keeps a core busy.
const REST: u32 = 10;
/// More files than this under one rule: the rule needs an `ignore`.
const MAX_FILES: usize = 50_000;
/// Actions kept for the tab, which shows the last five.
const KEPT: usize = 20;
const CALL: Duration = Duration::from_secs(600);

// ---------------------------------------------------------------- the rules

/// What a rule does, weakest first: a batch is named after its strongest.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Act {
    Sync,
    Restart,
    SyncRestart,
    SyncExec,
    Rebuild,
}

impl Act {
    fn parse(word: &str) -> Option<Act> {
        [Act::Sync, Act::Restart, Act::SyncRestart, Act::SyncExec, Act::Rebuild].into_iter().find(|act| act.word() == word)
    }
    pub fn word(self) -> &'static str {
        match self {
            Act::Sync => "sync",
            Act::Restart => "restart",
            Act::SyncRestart => "sync+restart",
            Act::SyncExec => "sync+exec",
            Act::Rebuild => "rebuild",
        }
    }
    fn copies(self) -> bool {
        matches!(self, Act::Sync | Act::SyncRestart | Act::SyncExec)
    }
    fn restarts(self) -> bool {
        matches!(self, Act::Restart | Act::SyncRestart)
    }
}

/// One `develop.watch` entry of a service.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rule {
    pub service: String,
    pub action: Act,
    /// The watched folder or file, a PC path.
    pub path: PathBuf,
    /// Where it lies in the container; empty for a rule that copies nothing.
    pub target: String,
    /// Both count from `path`.
    pub ignore: Vec<String>,
    pub include: Vec<String>,
    pub initial_sync: bool,
    /// `sync+exec`: what runs after the copy, as the service's user.
    pub command: Vec<String>,
    pub workdir: String,
    pub env: Vec<String>,
    /// The service's build folder, whose `.dockerignore` counts too; None: it runs a ready image.
    pub context: Option<PathBuf>,
}

/// A string or a list of strings.
fn texts(value: &Value) -> Vec<String> {
    match value {
        Value::String(one) => vec![one.clone()],
        Value::Array(many) => many.iter().filter_map(Value::as_str).map(String::from).collect(),
        _ => Vec::new(),
    }
}

/// The watch rules of a checked model, in the file's order.
pub fn rules_of(model: &Value) -> Result<Vec<Rule>, String> {
    let mut out = Vec::new();
    for (service, def) in model["services"].as_object().into_iter().flatten() {
        for entry in def["develop"]["watch"].as_array().into_iter().flatten() {
            let text = |key: &str| entry[key].as_str().unwrap_or_default().to_string();
            let word = text("action");
            let action = Act::parse(&word).ok_or_else(|| format!("{service}: '{word}' is not a watch action (sync, restart, sync+restart, sync+exec or rebuild)."))?;
            let (path, target) = (text("path"), text("target"));
            if path.is_empty() {
                return Err(format!("{service}: a watch rule needs a `path`."));
            }
            if action.copies() && !target.starts_with('/') {
                return Err(format!("{service}: a {word} rule needs a `target`, a full path in the container."));
            }
            let exec = &entry["exec"];
            let command = match &exec["command"] {
                Value::String(line) => vec!["sh".into(), "-c".into(), line.clone()],
                list => texts(list),
            };
            if action == Act::SyncExec && command.is_empty() {
                return Err(format!("{service}: a sync+exec rule needs `exec.command`."));
            }
            let env: Vec<String> = match &exec["environment"] {
                Value::Object(map) => map.iter().filter_map(|(key, value)| value.as_str().map(|value| format!("{key}={value}"))).collect(),
                list => texts(list),
            };
            out.push(Rule {
                service: service.clone(),
                action,
                path: PathBuf::from(path),
                target,
                ignore: texts(&entry["ignore"]),
                include: texts(&entry["include"]),
                initial_sync: entry["initial_sync"] == true,
                command,
                workdir: exec["working_dir"].as_str().unwrap_or_default().to_string(),
                env,
                context: def["build"].is_object().then(|| PathBuf::from(def["build"]["context"].as_str().unwrap_or("."))),
            });
        }
    }
    Ok(out)
}

fn rules_in(stacks: &Stacks, stack: &Stack) -> Result<Vec<Rule>, String> {
    let model: Value = serde_json::from_str(&stacks.read_checked(&stack.digest)?).map_err(|error| error.to_string())?;
    rules_of(&model)
}

/// The watch rules of `chat`'s stack `stack`, from the checked copy that is up.
pub fn rules(chat: &str, stack: &str) -> Result<Vec<Rule>, String> {
    let stacks = stacks::production()?;
    let up = stacks.get(chat, stack).ok_or_else(|| format!("No stack '{stack}' in this chat."))?;
    rules_in(stacks, &up)
}

// ---------------------------------------------------------------- which files count

enum Part {
    /// `**`: any number of folders.
    Any,
    Name(Regex),
}

/// One line in `.dockerignore`'s syntax; it covers what it names and everything below.
struct Pattern {
    /// `!line`: takes back what an earlier line covered.
    not: bool,
    parts: Vec<Part>,
}

/// One path segment's pattern: `*`, `?` and `[a-z]`. An invalid one is read letter by letter.
fn name_pattern(text: &str) -> Option<Regex> {
    let mut out = String::new();
    let mut rest = text.chars();
    while let Some(c) = rest.next() {
        match c {
            '*' => out.push_str(".*"),
            '?' => out.push('.'),
            '[' => {
                let class: String = rest.by_ref().take_while(|c| *c != ']').collect();
                let (not, class) = class.strip_prefix(['^', '!']).map_or(("", class.as_str()), |class| ("^", class));
                out.push_str(&format!("[{not}{}]", class.replace('\\', r"\\").replace('[', r"\[").replace('&', r"\&").replace('~', r"\~").replace('^', r"\^")));
            }
            c => out.push_str(&regex::escape(&c.to_string())),
        }
    }
    // Windows names compare without case.
    let flags = if cfg!(windows) { "(?is)" } else { "(?s)" };
    Regex::new(&format!("{flags}^{out}$")).or_else(|_| Regex::new(&format!("{flags}^{}$", regex::escape(text)))).ok()
}

impl Pattern {
    fn parse(line: &str) -> Option<Pattern> {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            return None;
        }
        let (not, line) = line.strip_prefix('!').map_or((false, line), |rest| (true, rest.trim()));
        let parts: Vec<Part> = line
            .split('/')
            .filter(|part| !part.is_empty() && *part != ".")
            .map(|part| if part == "**" { Some(Part::Any) } else { name_pattern(part).map(Part::Name) })
            .collect::<Option<_>>()?;
        (!parts.is_empty()).then_some(Pattern { not, parts })
    }
    /// It names `path` or a folder `path` lies in.
    fn covers(&self, path: &[&str]) -> bool {
        // `at[n]`: the parts so far can end after n segments.
        let mut at = vec![false; path.len() + 1];
        at[0] = true;
        for part in &self.parts {
            let mut next = vec![false; path.len() + 1];
            match part {
                Part::Any => {
                    let mut on = false;
                    for (n, reached) in at.iter().enumerate() {
                        on |= reached;
                        next[n] = on;
                    }
                }
                Part::Name(name) => {
                    for (n, segment) in path.iter().enumerate() {
                        next[n + 1] = at[n] && name.is_match(segment);
                    }
                }
            }
            at = next;
        }
        at[1..].contains(&true)
    }
}

/// The last pattern that covers `path` decides, as in `.dockerignore`.
fn covered(patterns: &[Pattern], path: &[&str]) -> bool {
    patterns.iter().rev().find(|pattern| pattern.covers(path)).is_some_and(|pattern| !pattern.not)
}

/// Files editors write beside the real one while they save.
fn editor_temp(name: &str) -> bool {
    let swap = name.starts_with('.') && [".swp", ".swx", ".swo"].iter().any(|end| name.ends_with(end));
    swap || name == "4913" || name == ".DS_Store" || name.ends_with('~') || name.starts_with(".#") || (name.starts_with('#') && name.ends_with('#') && name.len() > 1)
        || name.ends_with("___jb_tmp___") || name.ends_with("___jb_old___") || name.starts_with(".goutputstream-")
}

/// Which files under a rule's folder count, by their path from it (`src/App.jsx`).
struct Filter {
    ignore: Vec<Pattern>,
    include: Vec<Pattern>,
    docker: Vec<Pattern>,
    /// The rule's folder as seen from the `.dockerignore`.
    docker_at: Vec<String>,
}

impl Filter {
    fn new(rule: &Rule) -> Filter {
        let parse = |lines: &[String]| lines.iter().filter_map(|line| Pattern::parse(line)).collect::<Vec<_>>();
        let path = norm(&rule.path);
        let under = rule.context.as_ref().and_then(|context| path.strip_prefix(norm(context)).ok().map(|rest| (context.clone(), rest.to_path_buf())));
        let (folder, rest) = under.unwrap_or_else(|| (rule.path.clone(), PathBuf::new()));
        let docker = std::fs::read_to_string(folder.join(".dockerignore")).unwrap_or_default();
        Filter {
            ignore: parse(&rule.ignore),
            include: parse(&rule.include),
            docker: docker.trim_start_matches('\u{feff}').lines().filter_map(Pattern::parse).collect(),
            docker_at: rest.components().map(|part| part.as_os_str().to_string_lossy().into_owned()).collect(),
        }
    }
    fn ignored(&self, rel: &str) -> bool {
        let parts: Vec<&str> = rel.split('/').collect();
        if parts.contains(&".git") || parts.last().is_some_and(|name| editor_temp(name)) || covered(&self.ignore, &parts) {
            return true;
        }
        let from_docker: Vec<&str> = self.docker_at.iter().map(String::as_str).chain(parts).collect();
        covered(&self.docker, &from_docker)
    }
    fn keeps(&self, rel: &str) -> bool {
        !self.ignored(rel) && (self.include.is_empty() || covered(&self.include, &rel.split('/').collect::<Vec<_>>()))
    }
    /// Nothing below this folder can count: a `!line` could still take a file back.
    fn skips(&self, rel: &str) -> bool {
        self.ignored(rel) && (rel.split('/').any(|part| part == ".git") || !self.ignore.iter().chain(&self.docker).any(|pattern| pattern.not))
    }
}

// ---------------------------------------------------------------- what changed

/// Each file that counts, with its write time and size.
type Seen = BTreeMap<String, (u128, u64)>;

fn stamp(meta: &std::fs::Metadata) -> (u128, u64) {
    let written = meta.modified().ok().and_then(|at| at.duration_since(UNIX_EPOCH).ok()).map_or(0, |since| since.as_nanos());
    (written, meta.len())
}

fn inside(path: &Path, root: &Path) -> bool {
    norm(path).starts_with(norm(root))
}

/// The files of a rule now. A folder that can't be read is an error, never "all files are
/// gone": that would delete them in the container.
fn look(watched: &Watched, root: &Path) -> Result<Seen, String> {
    let path = &watched.rule.path;
    if !inside(path, root) {
        return Err(format!("{} leaves the sandbox; it is not watched.", path.display()));
    }
    let mut seen = Seen::new();
    if watched.one_file {
        match std::fs::symlink_metadata(path) {
            Ok(meta) if meta.is_file() => {
                seen.insert(file_name(path), stamp(&meta));
            }
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(format!("{}: {error}", path.display())),
            _ => {}
        }
        return Ok(seen);
    }
    let mut folders = vec![(path.clone(), String::new())];
    while let Some((folder, at)) = folders.pop() {
        let entries = match std::fs::read_dir(&folder) {
            Ok(entries) => entries,
            // A folder below the watched one went away meanwhile: its files did too.
            Err(error) if !at.is_empty() && error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(format!("{}: {error}", folder.display())),
        };
        for entry in entries {
            let entry = entry.map_err(|error| format!("{}: {error}", folder.display()))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let rel = if at.is_empty() { name } else { format!("{at}/{name}") };
            // A link (or junction) is neither here, so it is never followed.
            let Ok(kind) = entry.file_type() else { continue };
            if kind.is_dir() {
                if !watched.filter.skips(&rel) {
                    folders.push((entry.path(), rel));
                }
            } else if kind.is_file() && watched.filter.keeps(&rel) {
                let Ok(meta) = entry.metadata() else { continue };
                seen.insert(rel, stamp(&meta));
                if seen.len() > MAX_FILES {
                    return Err(format!("More than {MAX_FILES} files in {}: add the big folders to the rule's `ignore`.", path.display()));
                }
            }
        }
    }
    Ok(seen)
}

/// What one or more looks found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Changes {
    changed: BTreeSet<String>,
    gone: BTreeSet<String>,
    /// The start's `initial_sync`: only files the container has otherwise are copied.
    compare: bool,
    /// Something was saved or deleted, so the rule's restart or command runs too.
    saved: bool,
}

impl Changes {
    fn between(old: &Seen, new: &Seen) -> Changes {
        let changed: BTreeSet<String> = new.iter().filter(|(name, at)| old.get(*name) != Some(at)).map(|(name, _)| name.clone()).collect();
        let gone: BTreeSet<String> = old.keys().filter(|name| !new.contains_key(*name)).cloned().collect();
        let saved = !changed.is_empty() || !gone.is_empty();
        Changes { changed, gone, compare: false, saved }
    }
    fn is_empty(&self) -> bool {
        self.changed.is_empty() && self.gone.is_empty()
    }
    /// `later` on top: a file's last state counts.
    fn add(&mut self, later: Changes) {
        self.gone.retain(|name| !later.changed.contains(name));
        self.changed.retain(|name| !later.gone.contains(name));
        self.changed.extend(later.changed);
        self.gone.extend(later.gone);
        self.compare |= later.compare;
        self.saved |= later.saved;
    }
}

/// Holds changes back until nothing changed for [`QUIET`].
#[derive(Default)]
struct Burst {
    held: Changes,
    last: Option<Instant>,
}

impl Burst {
    fn feed(&mut self, now: Instant, found: Changes) -> Option<Changes> {
        if !found.is_empty() {
            self.held.add(found);
            self.last = Some(now);
            return None;
        }
        if self.last.is_some_and(|last| now.duration_since(last) >= QUIET) {
            self.last = None;
            return Some(std::mem::take(&mut self.held));
        }
        None
    }
}

// ---------------------------------------------------------------- the engine

/// What an action needs from the engine; a fake in tests.
trait Hands: Send + Sync {
    /// `podman <args>` on the running VM: its output, or the sentence it failed with.
    fn podman(&self, args: &[String]) -> Result<String, String>;
    /// One job for one service of the stack (`Restart`, or `Update`: build, then recreate only it).
    fn service(&self, chat: &str, stack: &str, service: &str, verb: Verb) -> Result<(), String>;
}

/// The engine of one watched chat.
struct Live {
    chat: String,
}

fn tail(text: &str) -> String {
    let text = text.trim();
    let skip = text.chars().count().saturating_sub(800);
    text.chars().skip(skip).collect()
}

impl Hands for Live {
    fn podman(&self, args: &[String]) -> Result<String, String> {
        let engine = vm::production_for(&self.chat).ok_or("Ducky's Linux VM isn't set up on this PC.")?;
        if engine.state() != EngineState::Ready {
            return Err("Ducky's Linux VM isn't running; start the project, then save again.".into());
        }
        let job = JobSpec { program: "podman".into(), args: args.to_vec(), cwd: None, env: Vec::new(), timeout: CALL };
        let ran = engine.run(&OperationKey(format!("watch:{}", crate::api::uuid4())), &OwnerKey::new("ducky", "watch"), &job).map_err(|error| error.to_string())?;
        if ran.exit_code != 0 {
            let said = tail(&String::from_utf8_lossy(&ran.stderr));
            return Err(if said.is_empty() { format!("podman {} ended with {}", args.first().map_or("", String::as_str), ran.exit_code) } else { said });
        }
        Ok(String::from_utf8_lossy(&ran.stdout).into_owned())
    }
    fn service(&self, chat: &str, stack: &str, service: &str, verb: Verb) -> Result<(), String> {
        let owner = OwnerKey::new(chat, stack);
        let checks = project_services::checks();
        let seen = checks.generation(&owner, service)?;
        let change = Change {
            request: crate::api::uuid4(),
            owner,
            resource: service.into(),
            seen,
            verb,
            args: Vec::new(),
            input: Input::None,
            grant: None,
            last_good: None,
            temps: Vec::new(),
        };
        let out = project_services::submit(project_services::operations(), checks, change)?;
        let job = &out["job"];
        if job["state"] == "succeeded" {
            return Ok(());
        }
        let said = ["stderr", "detail"].iter().filter_map(|key| job[*key].as_str()).map(tail).find(|text| !text.is_empty());
        Err(said.unwrap_or_else(|| format!("{} {service}: the job ended as {}", verb.word(), job["state"].as_str().unwrap_or("unknown"))))
    }
}

fn words(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| item.to_string()).collect()
}

// ---------------------------------------------------------------- one watched stack

struct Watched {
    rule: Rule,
    filter: Filter,
    /// The rule names a file, so its `target` is that file's place.
    one_file: bool,
}

fn file_name(path: &Path) -> String {
    path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default()
}

impl Watched {
    fn new(rule: Rule) -> Watched {
        Watched { filter: Filter::new(&rule), one_file: rule.path.is_file(), rule }
    }
    /// The container's folder this rule fills, and `rel`'s path below it.
    fn place(&self, rel: &str) -> (String, String) {
        let target = self.rule.target.as_str();
        if !self.one_file || target.ends_with('/') {
            return (format!("{}/", target.trim_end_matches('/')), rel.to_string());
        }
        let (folder, name) = target.rsplit_once('/').unwrap_or(("", target));
        (format!("{folder}/"), name.to_string())
    }
    fn inside_path(&self, rel: &str) -> String {
        let (folder, name) = self.place(rel);
        format!("{folder}{name}")
    }
    fn pc_path(&self, rel: &str) -> PathBuf {
        if self.one_file { self.rule.path.clone() } else { self.rule.path.join(rel) }
    }
}

#[derive(Default)]
struct Lane {
    busy: bool,
    /// What the next round does, by rule.
    waiting: BTreeMap<usize, Changes>,
}

#[derive(Debug, PartialEq, Eq)]
enum End {
    /// Turned off, or the stack or its sandbox is gone.
    Over,
    /// The stack came up from another checked copy: its rules are read again.
    Changed,
}

struct Watch {
    chat: String,
    stack: String,
    digest: String,
    root: PathBuf,
    /// Where files are laid out before they are copied in; outside every sandbox.
    scratch: PathBuf,
    rules: Vec<Watched>,
    /// Each rule's files when the watch was turned on ([`starting_point`]).
    start: Mutex<Vec<Option<Seen>>>,
    lanes: Mutex<BTreeMap<String, Lane>>,
    log: Mutex<VecDeque<Value>>,
    /// Why a rule can't be followed right now.
    problem: Mutex<String>,
    off: AtomicBool,
    hands: Arc<dyn Hands>,
    /// The digest of the stack that is up now; None: it was taken down.
    now: Box<dyn Fn() -> Option<String> + Send + Sync>,
}

fn held<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(|error| error.into_inner())
}

impl Watch {
    /// Looks until the watch is over. Blocks: it runs on its own thread.
    fn follow(self: &Arc<Self>) -> End {
        let mut seen = std::mem::take(&mut *held(&self.start));
        seen.resize(self.rules.len(), None);
        let mut bursts: Vec<Burst> = self.rules.iter().map(|_| Burst::default()).collect();
        loop {
            if self.off.load(Ordering::Relaxed) || !self.root.is_dir() {
                return End::Over;
            }
            match (self.now)() {
                None => return End::Over,
                Some(digest) if digest != self.digest => return End::Changed,
                Some(_) => {}
            }
            let began = Instant::now();
            let mut problem = String::new();
            for (at, watched) in self.rules.iter().enumerate() {
                let files = match look(watched, &self.root) {
                    Ok(files) => files,
                    Err(why) => {
                        problem = why;
                        continue;
                    }
                };
                let found = match &seen[at] {
                    Some(old) => Changes::between(old, &files),
                    None => {
                        if watched.rule.initial_sync && watched.rule.action.copies() && !files.is_empty() {
                            self.push(at, Changes { changed: files.keys().cloned().collect(), compare: true, ..Changes::default() });
                        }
                        Changes::default()
                    }
                };
                seen[at] = Some(files);
                if let Some(batch) = bursts[at].feed(Instant::now(), found) {
                    self.push(at, batch);
                }
            }
            *held(&self.problem) = problem;
            let rest = if bursts.iter().any(|burst| burst.last.is_some()) { BUSY_LOOK } else { IDLE_LOOK };
            std::thread::sleep(rest.max(began.elapsed() * REST));
        }
    }

    /// Gives a batch to its service's lane; an idle lane starts working on it.
    fn push(self: &Arc<Self>, rule: usize, batch: Changes) {
        let service = self.rules[rule].rule.service.clone();
        let mut lanes = held(&self.lanes);
        let lane = lanes.entry(service.clone()).or_default();
        lane.waiting.entry(rule).or_default().add(batch);
        if !std::mem::replace(&mut lane.busy, true) {
            let me = Arc::clone(self);
            std::thread::spawn(move || me.work(&service));
        }
    }

    /// One round after the other until nothing waits.
    fn work(&self, service: &str) {
        loop {
            let round = {
                let mut lanes = held(&self.lanes);
                let lane = lanes.entry(service.to_string()).or_default();
                if lane.waiting.is_empty() || self.off.load(Ordering::Relaxed) {
                    lane.busy = false;
                    return;
                }
                std::mem::take(&mut lane.waiting)
            };
            self.act(service, &round);
        }
    }

    fn act(&self, service: &str, round: &BTreeMap<usize, Changes>) {
        let rules: Vec<(&Watched, &Changes)> = round.iter().map(|(at, changes)| (&self.rules[*at], changes)).collect();
        let Some(strongest) = rules.iter().map(|(watched, _)| watched.rule.action).max() else { return };
        let all = || rules.iter().flat_map(|(_, changes)| changes.changed.iter().chain(&changes.gone)).cloned().collect::<Vec<String>>();
        // A new image holds every file as it is now, so nothing else is left to do.
        let done = if strongest == Act::Rebuild { self.rebuild(service, rules[0].0.rule.context.is_some()).map(|()| all()) } else { self.update(service, &rules) };
        let (files, error) = match done {
            Ok(files) if files.is_empty() => return, // the start's compare found nothing to copy
            Ok(files) => (files, String::new()),
            Err(why) => (all(), why),
        };
        let mut log = held(&self.log);
        log.push_front(json!({
            "at": (super::paths::now() * 1000.0) as u64, "service": service, "action": strongest.word(),
            "files": files.iter().take(3).collect::<Vec<_>>(), "count": files.len(), "ok": error.is_empty(), "error": error,
        }));
        log.truncate(KEPT);
    }

    /// The service's running containers.
    fn containers(&self, service: &str) -> Result<Vec<String>, String> {
        let project = format!("label=com.docker.compose.project={}", project_name(&self.chat, &self.stack));
        let out = self.hands.podman(&words(&["ps", "--filter", &project, "--filter", &format!("label=com.docker.compose.service={service}"), "--format", "{{.ID}}"]))?;
        let ids: Vec<String> = out.split_whitespace().map(String::from).collect();
        if ids.is_empty() { Err(format!("{service} isn't running.")) } else { Ok(ids) }
    }

    /// Copies, then restarts, then runs the commands. Answers the files it acted on.
    fn update(&self, service: &str, rules: &[(&Watched, &Changes)]) -> Result<Vec<String>, String> {
        let boxes = if rules.iter().any(|(watched, _)| watched.rule.action.copies()) { self.containers(service)? } else { Vec::new() };
        let mut files = BTreeSet::new();
        for (watched, changes) in rules {
            if watched.rule.action.copies() {
                for container in &boxes {
                    files.extend(self.copy(watched, changes, container)?);
                }
            } else {
                files.extend(changes.changed.iter().chain(&changes.gone).cloned());
            }
        }
        let saved = || rules.iter().filter(|(_, changes)| changes.saved).map(|(watched, _)| &watched.rule);
        if saved().any(|rule| rule.action.restarts()) {
            self.hands.service(&self.chat, &self.stack, service, Verb::Restart)?;
        }
        for rule in saved().filter(|rule| rule.action == Act::SyncExec) {
            for container in &boxes {
                // No `--user`: the command runs as the service's own user.
                let mut args = words(&["exec"]);
                if !rule.workdir.is_empty() {
                    args.extend(["--workdir".to_string(), rule.workdir.clone()]);
                }
                for pair in &rule.env {
                    args.extend(["--env".to_string(), pair.clone()]);
                }
                args.push(container.clone());
                args.extend(rule.command.iter().cloned());
                self.hands.podman(&args).map_err(|why| format!("{} failed: {why}", rule.command.join(" ")))?;
            }
        }
        Ok(files.into_iter().collect())
    }

    /// Brings one container's copy of the rule's files up to date.
    fn copy(&self, watched: &Watched, changes: &Changes, container: &str) -> Result<Vec<String>, String> {
        let gone: Vec<&String> = changes.gone.iter().collect();
        for some in gone.chunks(100) {
            let mut args = words(&["exec", "--user", "0", container, "rm", "-rf", "--"]);
            args.extend(some.iter().map(|rel| watched.inside_path(rel)));
            self.hands.podman(&args)?;
        }
        let staged = self.scratch.join(crate::api::uuid4());
        let copied = self.copy_in(watched, changes, container, &staged);
        let _ = std::fs::remove_dir_all(&staged);
        Ok(copied?.into_iter().chain(changes.gone.iter().cloned()).collect())
    }

    /// Lays the changed files out in `staged` and copies them in with one call.
    fn copy_in(&self, watched: &Watched, changes: &Changes, container: &str, staged: &Path) -> Result<Vec<String>, String> {
        let there = if changes.compare { self.sums(watched, container) } else { BTreeMap::new() };
        let mut copied = Vec::new();
        for rel in &changes.changed {
            let from = watched.pc_path(rel);
            // Checked again right before the copy: the sandbox can put a link here meanwhile.
            if !std::fs::symlink_metadata(&from).is_ok_and(|meta| meta.is_file()) || !inside(&from, &self.root) {
                continue;
            }
            let bytes = read_saved(&from)?;
            if changes.compare && there.get(&watched.inside_path(rel)) == Some(&hash(&bytes)) {
                continue;
            }
            let to = staged.join(watched.place(rel).1);
            std::fs::create_dir_all(to.parent().unwrap_or(staged)).and_then(|()| std::fs::write(&to, bytes)).map_err(|error| format!("{rel}: {error}"))?;
            #[cfg(unix)]
            if let Ok(meta) = std::fs::metadata(&from) {
                let _ = std::fs::set_permissions(&to, meta.permissions());
            }
            copied.push(rel.clone());
        }
        if copied.is_empty() {
            return Ok(copied);
        }
        let folder = watched.place("").0;
        // The service's own user makes the folder when it may, so it owns it.
        if self.hands.podman(&words(&["exec", container, "mkdir", "-p", &folder])).is_err() {
            let _ = self.hands.podman(&words(&["exec", "--user", "0", container, "mkdir", "-p", &folder]));
        }
        let from = vm::paths::client_path(&staged.to_string_lossy()).ok_or("Ducky's Linux VM can't see its copy folder.")?;
        // `--archive` gives the files to the container's user, so its program can change them.
        self.hands.podman(&words(&["cp", "--archive=true", "--overwrite", &format!("{from}/."), &format!("{container}:{folder}")]))?;
        Ok(copied)
    }

    /// The SHA-256 of each file the container has under the rule's target; empty when the image
    /// has no tools to tell (then every file is copied).
    fn sums(&self, watched: &Watched, container: &str) -> BTreeMap<String, String> {
        let script = r#"find "$1" -type f -exec sha256sum {} +"#;
        let out = self.hands.podman(&words(&["exec", "--user", "0", container, "sh", "-c", script, "sh", &watched.rule.target])).unwrap_or_default();
        out.lines().filter_map(|line| line.split_once("  ")).map(|(sum, path)| (path.replace("//", "/"), sum.to_string())).collect()
    }

    /// Builds the service again and recreates only it; the image that replaced goes when nothing
    /// else uses it.
    fn rebuild(&self, service: &str, built: bool) -> Result<(), String> {
        if !built {
            return Err(format!("{service} runs a ready image, so there is nothing to rebuild: start the project from the Compose page with a `build` for {service}."));
        }
        let image = || {
            let container = self.containers(service).ok()?.into_iter().next()?;
            self.hands.podman(&words(&["inspect", "--format", "{{.Image}}", &container])).ok().map(|id| id.trim().to_string()).filter(|id| !id.is_empty())
        };
        let old = image();
        self.hands.service(&self.chat, &self.stack, service, Verb::Update)?;
        if let (Some(old), Some(new)) = (old, image()) {
            if old != new {
                self.drop_image(&old);
            }
        }
        Ok(())
    }

    /// Never forced: Podman refuses an image a container or another image still uses. A second
    /// name, or the name a rollback goes back to, means somebody else counts on it.
    fn drop_image(&self, id: &str) {
        let names = self.hands.podman(&words(&["image", "inspect", "--format", "{{json .RepoTags}}", id]));
        let Ok(names) = names.map(|out| texts(&serde_json::from_str(&out).unwrap_or_default())) else { return };
        if names.len() <= 1 && !names.iter().any(|name| name.ends_with("-rollback")) {
            let _ = self.hands.podman(&words(&["image", "rm", id]));
        }
    }
}

fn hash(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect()
}

/// An editor can still hold the file for a moment after its last write.
fn read_saved(path: &Path) -> Result<Vec<u8>, String> {
    let mut last = String::new();
    for _ in 0..5 {
        match std::fs::read(path) {
            Ok(bytes) => return Ok(bytes),
            Err(error) => last = format!("{}: {error}", file_name(path)),
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err(last)
}

// ---------------------------------------------------------------- the watches that are on

/// By chat and stack. Gone with Ducky: nothing here outlives the program.
static WATCHES: LazyLock<Mutex<BTreeMap<(String, String), Arc<Watch>>>> = LazyLock::new(Mutex::default);

/// The files as they are before anyone is told that the watch is on: a file saved right after
/// that is a change, never the state it starts from. None: the first look decides
/// (`initial_sync` compares every file, and a folder that can't be read is told by that look).
fn starting_point(rules: &[Watched], root: &Path) -> Vec<Option<Seen>> {
    rules.iter().map(|watched| if watched.rule.initial_sync && watched.rule.action.copies() { None } else { look(watched, root).ok() }).collect()
}

/// Where files are laid out for the copy: outside every sandbox, and where Podman's client sees
/// them. On Linux and macOS it runs in the VM, whose only folder of this PC is the sandboxes one.
fn scratch_for(os: vm::engine::Os, app_data: &Path, sandboxes: &Path) -> PathBuf {
    if os.lima() { sandboxes.join(".ducky-watch") } else { app_data.join("vm").join("watch") }
}

fn load(stacks: &'static Stacks, stack: &Stack) -> Result<Arc<Watch>, String> {
    let (chat, name) = (stack.chat.clone(), stack.name.clone());
    let root = super::paths::sandbox_dir(&chat, false)?;
    let rules: Vec<Watched> = rules_in(stacks, stack)?.into_iter().map(Watched::new).collect();
    Ok(Arc::new(Watch {
        chat: chat.clone(),
        stack: name.clone(),
        digest: stack.digest.clone(),
        start: Mutex::new(starting_point(&rules, &root)),
        root,
        scratch: scratch_for(vm::engine::Os::current(), &crate::app_data_dir(), &super::paths::root()),
        rules,
        lanes: Mutex::default(),
        log: Mutex::default(),
        problem: Mutex::default(),
        off: AtomicBool::new(false),
        hands: Arc::new(Live { chat: chat.clone() }),
        now: Box::new(move || stacks.get(&chat, &name).map(|stack| stack.digest)),
    }))
}

/// Follows `watch` and, when its stack comes up from another copy, the watch that replaces it.
fn drive(stacks: &'static Stacks, mut watch: Arc<Watch>) {
    let key = (watch.chat.clone(), watch.stack.clone());
    while watch.follow() == End::Changed {
        let next = stacks.get(&key.0, &key.1).and_then(|stack| load(stacks, &stack).ok()).filter(|next| !next.rules.is_empty());
        watch.off.store(true, Ordering::Relaxed);
        let Some(next) = next else { break };
        *held(&next.log) = std::mem::take(&mut *held(&watch.log));
        let mut all = held(&WATCHES);
        // Turned off or replaced meanwhile: that stands.
        if !all.get(&key).is_some_and(|on| Arc::ptr_eq(on, &watch)) {
            return;
        }
        all.insert(key.clone(), Arc::clone(&next));
        watch = next;
    }
    watch.off.store(true, Ordering::Relaxed);
    let mut all = held(&WATCHES);
    if all.get(&key).is_some_and(|on| Arc::ptr_eq(on, &watch)) {
        all.remove(&key);
    }
}

fn turn(stacks: &'static Stacks, stack: &Stack, on: bool) -> Result<(), String> {
    let key = (stack.chat.clone(), stack.name.clone());
    if !on {
        if let Some(watch) = held(&WATCHES).remove(&key) {
            watch.off.store(true, Ordering::Relaxed);
        }
        return Ok(());
    }
    if held(&WATCHES).contains_key(&key) {
        return Ok(());
    }
    let watch = load(stacks, stack)?;
    if watch.rules.is_empty() {
        return Err(format!("The stack '{}' has no watch rules (`develop.watch` in its compose file).", stack.name));
    }
    if let Entry::Vacant(free) = held(&WATCHES).entry(key) {
        free.insert(Arc::clone(&watch));
        std::thread::spawn(move || drive(stacks, watch));
    }
    Ok(())
}

/// One stack as the tab shows it.
fn shown(stack: &Stack) -> Value {
    let watch = held(&WATCHES).get(&(stack.chat.clone(), stack.name.clone())).cloned();
    let (rules, mut problem) = match rules(&stack.chat, &stack.name) {
        Ok(rules) => (rules, String::new()),
        Err(why) => (Vec::new(), why),
    };
    if let Some(watch) = &watch {
        let now = held(&watch.problem).clone();
        problem = if now.is_empty() { problem } else { now };
    }
    let root = super::paths::sandbox_dir(&stack.chat, false).map(|root| norm(&root)).unwrap_or_default();
    let rules: Vec<Value> = rules
        .iter()
        .map(|rule| {
            let path = norm(&rule.path);
            let path = path.strip_prefix(&root).unwrap_or(&path).to_string_lossy().replace('\\', "/");
            json!({"service": rule.service, "action": rule.action.word(), "path": path, "target": rule.target})
        })
        .collect();
    let actions: Vec<Value> = watch.as_ref().map(|watch| held(&watch.log).iter().take(5).cloned().collect()).unwrap_or_default();
    json!({"project": stack.name, "on": watch.is_some(), "rules": rules, "actions": actions, "problem": problem})
}

/// Turns the watch of `project` on or off (`on` None: only reads) and answers the chat's
/// stacks, or the one that was named.
fn answer(chat: &str, project: &str, on: Option<bool>) -> Value {
    if chat.is_empty() {
        return refusal("invalid", "Watch mode needs the chat whose stack it follows (chat_id).".into(), None);
    }
    let stacks = match stacks::production() {
        Ok(stacks) => stacks,
        Err(why) => return refusal("unknown", why, None),
    };
    let mine: Vec<Stack> = stacks.mine(chat).into_iter().filter(|stack| project.is_empty() || stack.name == project || stack.project == project).collect();
    if !project.is_empty() && mine.is_empty() {
        return refusal("not_found", format!("No stack '{project}' in this chat."), Some("Start the project first."));
    }
    if let Some(on) = on {
        let [stack] = mine.as_slice() else {
            return refusal("invalid", "Say which project to watch; nothing changed.".into(), None);
        };
        if let Err(why) = turn(stacks, stack, on) {
            return refusal("invalid", why, None);
        }
    }
    json!({"ok": true, "projects": mine.iter().map(shown).collect::<Vec<_>>()})
}

async fn answer_off_thread(chat: String, project: String, on: Option<bool>) -> Value {
    if let Some(later) = platform_notice::later_here("compose_watch") {
        return later;
    }
    tokio::task::spawn_blocking(move || answer(&chat, &project, on)).await.unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
}

fn text(args: &Value, keys: &[&str]) -> String {
    keys.iter().filter_map(|key| args[*key].as_str()).map(str::trim).find(|text| !text.is_empty()).unwrap_or_default().to_string()
}

/// `sandbox_watch(project, on, chat_id)`: `on` null only reads, `project` "" is every stack of
/// the chat.
pub async fn tab(_api: Arc<Api>, _name: &'static str, args: Fields) -> Value {
    let args = Value::Object(args);
    answer_off_thread(text(&args, &["chat_id", "conv_id"]), text(&args, &["project"]), args["on"].as_bool()).await
}

/// An agent's call; `who` says which chat asks.
pub async fn agent(args: Value, who: Value) -> Value {
    answer_off_thread(text(&who, &["chat", "chat_id", "conv_id"]), text(&args, &["project", "name"]), args["on"].as_bool()).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn folder(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("ducky-watch-{tag}-{}", crate::api::uuid4()));
        std::fs::create_dir_all(root.join("web").join("src")).unwrap();
        root
    }

    fn rule(root: &Path, action: Act) -> Rule {
        Rule {
            service: "web".into(),
            action,
            path: root.join("web"),
            target: "/src/web".into(),
            ignore: Vec::new(),
            include: Vec::new(),
            initial_sync: false,
            command: Vec::new(),
            workdir: String::new(),
            env: Vec::new(),
            context: Some(root.join("web")),
        }
    }

    type Says = Box<dyn Fn(&[String]) -> Result<String, String> + Send + Sync>;
    type Job = Box<dyn Fn(Verb) -> Result<(), String> + Send + Sync>;

    struct Fake {
        calls: Mutex<Vec<String>>,
        says: Says,
        job: Job,
    }

    impl Fake {
        fn calls(&self, start: &str) -> Vec<String> {
            held(&self.calls).iter().filter(|call| call.starts_with(start)).cloned().collect()
        }
    }

    impl Hands for Fake {
        fn podman(&self, args: &[String]) -> Result<String, String> {
            held(&self.calls).push(args.join(" "));
            match args[0].as_str() {
                "ps" => Ok("c1\n".into()),
                _ => (self.says)(args),
            }
        }
        fn service(&self, _chat: &str, stack: &str, service: &str, verb: Verb) -> Result<(), String> {
            held(&self.calls).push(format!("job {} {stack}/{service}", verb.word()));
            (self.job)(verb)
        }
    }

    fn fake(says: Says, job: Job) -> Arc<Fake> {
        Arc::new(Fake { calls: Mutex::default(), says, job })
    }

    fn quiet() -> Arc<Fake> {
        fake(Box::new(|_| Ok(String::new())), Box::new(|_| Ok(())))
    }

    fn watch(root: &Path, rules: Vec<Rule>, hands: &Arc<Fake>, now: impl Fn() -> Option<String> + Send + Sync + 'static) -> Arc<Watch> {
        Arc::new(Watch {
            chat: "chat-a".into(),
            stack: "shop".into(),
            digest: "d1".into(),
            root: root.to_path_buf(),
            scratch: root.join("scratch"),
            rules: rules.into_iter().map(Watched::new).collect(),
            start: Mutex::default(),
            lanes: Mutex::default(),
            log: Mutex::default(),
            problem: Mutex::default(),
            off: AtomicBool::new(false),
            hands: Arc::clone(hands) as Arc<dyn Hands>,
            now: Box::new(now),
        })
    }

    fn up() -> Option<String> {
        Some("d1".into())
    }

    fn saved(names: &[&str]) -> Changes {
        Changes { changed: names.iter().map(|name| name.to_string()).collect(), saved: true, ..Changes::default() }
    }

    fn idle(watch: &Watch) {
        let until = Instant::now() + Duration::from_secs(10);
        while held(&watch.lanes).values().any(|lane| lane.busy) {
            assert!(Instant::now() < until, "the lane never got idle");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn the_five_actions_are_read() {
        let model = json!({"services": {
            "web": {"build": {"context": "/p/web"}, "develop": {"watch": [
                {"action": "sync", "path": "/p/web", "target": "/src/web", "ignore": ["node_modules/"], "initial_sync": true},
                {"action": "rebuild", "path": "/p/web/package.json"},
                {"action": "restart", "path": "/p/web/conf"},
                {"action": "sync+restart", "path": "/p/nginx.conf", "target": "/etc/nginx.conf", "include": "*.conf"},
                {"action": "sync+exec", "path": "/p/web", "target": "/src/web", "exec": {"command": ["npm", "run", "css"], "working_dir": "/src", "environment": {"A": "1"}}},
            ]}},
            "db": {"image": "postgres:16"},
        }});
        let rules = rules_of(&model).unwrap();
        assert_eq!(rules.iter().map(|rule| rule.action.word()).collect::<Vec<_>>(), ["sync", "rebuild", "restart", "sync+restart", "sync+exec"]);
        assert!(rules.iter().all(|rule| rule.service == "web" && rule.context == Some("/p/web".into())));
        assert_eq!((rules[0].target.as_str(), rules[0].ignore.clone(), rules[0].initial_sync), ("/src/web", vec!["node_modules/".to_string()], true));
        assert_eq!(rules[3].include, ["*.conf"]);
        assert_eq!((rules[4].command.join(" "), rules[4].workdir.as_str(), rules[4].env.clone()), ("npm run css".into(), "/src", vec!["A=1".to_string()]));
        for bad in [json!({"action": "copy", "path": "/p"}), json!({"action": "sync", "path": "/p"}), json!({"action": "sync+exec", "path": "/p", "target": "/x"}), json!({"action": "rebuild"})] {
            assert!(rules_of(&json!({"services": {"web": {"develop": {"watch": [bad]}}}})).is_err());
        }
    }

    #[test]
    fn ignores_are_relative_to_their_path() {
        let root = folder("ignore");
        std::fs::write(root.join(".dockerignore"), "# made\nweb/dist\n**/*.log\n!web/keep.log\n").unwrap();
        let filter = Filter::new(&Rule { ignore: vec!["src/gen/".into(), "*.py[co]".into()], context: Some(root.clone()), ..rule(&root, Act::Sync) });
        for gone in ["src/gen/a.js", "a.pyc", ".git/HEAD", "src/.App.jsx.swp", "src/App.jsx~", "src/4913", "dist/x.js", "src/deep/x.log"] {
            assert!(!filter.keeps(gone), "{gone}");
        }
        // `src/gen` of the rule's folder, never of the project's; `dist` only where the file says.
        for kept in ["src/App.jsx", "web/src/gen/a.js", "src/dist/x.js", "src/a.pyc", "keep.log"] {
            assert!(filter.keeps(kept), "{kept}");
        }
        assert!(filter.skips(".git"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn include_keeps_only_its_files() {
        let root = folder("include");
        let filter = Filter::new(&Rule { include: vec!["*.go".into(), "src/**/*.css".into()], ignore: vec!["old.go".into()], ..rule(&root, Act::Sync) });
        assert!(filter.keeps("main.go") && filter.keeps("src/a/b.css") && filter.keeps("src/b.css"));
        assert!(!filter.keeps("old.go") && !filter.keeps("src/main.go") && !filter.keeps("README.md"));
        assert!(!filter.skips("src"), "a folder is still opened: its files are judged");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_link_out_of_the_sandbox_is_never_read() {
        let (root, away) = (folder("link"), folder("away"));
        std::fs::write(away.join("web").join("key.txt"), "secret").unwrap();
        std::fs::write(root.join("web").join("a.js"), "a").unwrap();
        super::super::paths::tests::link_folder(&away.join("web"), &root.join("web").join("out"));
        let files = look(&Watched::new(rule(&root, Act::Sync)), &root).unwrap();
        assert_eq!(files.keys().collect::<Vec<_>>(), ["a.js"]);
        assert!(look(&Watched::new(Rule { path: away.join("web"), ..rule(&root, Act::Sync) }), &root).is_err());
        let _ = std::fs::remove_dir(root.join("web").join("out"));
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&away);
    }

    #[test]
    fn a_burst_is_one_action() {
        let root = folder("burst");
        std::fs::write(root.join("web").join("src").join("App.jsx"), "new").unwrap();
        let (start, mut burst, mut batches) = (Instant::now(), Burst::default(), Vec::new());
        for n in 0..40 {
            batches.extend(burst.feed(start + Duration::from_millis(n * 20), saved(&["src/App.jsx"])));
        }
        let last = start + Duration::from_millis(39 * 20);
        batches.extend(burst.feed(last + Duration::from_millis(299), Changes::default()));
        assert!(batches.is_empty(), "still inside the 300 ms");
        batches.extend(burst.feed(last + QUIET, Changes::default()));
        batches.extend(burst.feed(last + QUIET * 2, Changes::default()));
        assert_eq!(batches, [saved(&["src/App.jsx"])]);

        let hands = quiet();
        let watch = watch(&root, vec![rule(&root, Act::Sync)], &hands, up);
        watch.push(0, batches.remove(0));
        idle(&watch);
        let copies = hands.calls("cp ");
        assert_eq!(copies.len(), 1, "{copies:?}");
        assert!(copies[0].ends_with("/. c1:/src/web/") && copies[0].contains("--archive=true"), "{copies:?}");
        let log = held(&watch.log).clone();
        assert_eq!((log.len(), &log[0]["action"], &log[0]["files"], &log[0]["ok"]), (1, &json!("sync"), &json!(["src/App.jsx"]), &json!(true)));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_change_during_a_rebuild_runs_once_more() {
        let root = folder("round");
        let (began, begins) = mpsc::channel();
        let (go, wait) = mpsc::channel::<()>();
        let (began, wait) = (Mutex::new(began), Mutex::new(wait));
        let hands = fake(Box::new(|_| Ok(String::new())), Box::new(move |_| {
            held(&began).send(()).unwrap();
            held(&wait).recv_timeout(Duration::from_secs(10)).map_err(|error| error.to_string())
        }));
        let watch = watch(&root, vec![rule(&root, Act::Rebuild)], &hands, up);
        watch.push(0, saved(&["package.json"]));
        begins.recv_timeout(Duration::from_secs(10)).unwrap();
        for _ in 0..3 {
            watch.push(0, saved(&["package.json"]));
        }
        go.send(()).unwrap();
        go.send(()).unwrap();
        idle(&watch);
        assert_eq!(hands.calls("job "), ["job update shop/web", "job update shop/web"], "only that service, and one more round");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_deleted_file_is_deleted_inside() {
        let root = folder("gone");
        let file = root.join("web").join("src").join("old.js");
        std::fs::write(&file, "x").unwrap();
        let hands = quiet();
        let watch = watch(&root, vec![rule(&root, Act::Sync)], &hands, up);
        let before = look(&watch.rules[0], &root).unwrap();
        std::fs::remove_file(&file).unwrap();
        watch.push(0, Changes::between(&before, &look(&watch.rules[0], &root).unwrap()));
        idle(&watch);
        assert_eq!(hands.calls("exec "), ["exec --user 0 c1 rm -rf -- /src/web/src/old.js"]);
        assert!(hands.calls("cp ").is_empty());
        // A folder that can't be read is a problem, never "every file is gone".
        std::fs::remove_dir_all(root.join("web")).unwrap();
        assert!(look(&watch.rules[0], &root).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn restart_and_exec_follow_the_copy() {
        let root = folder("after");
        std::fs::write(root.join("web").join("a.conf"), "x").unwrap();
        let hands = quiet();
        let command = Rule { command: vec!["reload".into()], workdir: "/srv".into(), ..rule(&root, Act::SyncExec) };
        let watch = watch(&root, vec![rule(&root, Act::SyncRestart), command], &hands, up);
        watch.push(0, saved(&["a.conf"]));
        idle(&watch);
        watch.push(1, saved(&["a.conf"]));
        idle(&watch);
        let calls: Vec<String> = held(&hands.calls).iter().filter(|call| !call.starts_with("ps") && !call.contains("mkdir")).map(|call| call.split(' ').next().unwrap().to_string()).collect();
        assert_eq!(calls, ["cp", "job", "cp", "exec"]);
        assert_eq!(hands.calls("exec --workdir"), ["exec --workdir /srv c1 reload"], "as the service's user");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_first_compare_copies_only_what_differs() {
        let root = folder("first");
        for (name, text) in [("same.js", "same"), ("new.js", "new")] {
            std::fs::write(root.join("web").join(name), text).unwrap();
        }
        let same = hash(b"same");
        let hands = fake(Box::new(move |args| Ok(if args.iter().any(|arg| arg.contains("sha256sum")) { format!("{same}  /src/web/same.js\n") } else { String::new() })), Box::new(|_| Ok(())));
        let watch = watch(&root, vec![rule(&root, Act::SyncRestart)], &hands, up);
        watch.push(0, Changes { changed: ["same.js".to_string(), "new.js".to_string()].into(), compare: true, ..Changes::default() });
        idle(&watch);
        assert_eq!(held(&watch.log)[0]["files"], json!(["new.js"]));
        assert!(hands.calls("job ").is_empty(), "nothing was saved, so nothing restarts");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_old_image_goes_after_a_rebuild() {
        let root = folder("image");
        for (names, removed) in [(r#"["localhost/ducky-img-1:latest"]"#, true), ("[]", true), (r#"["localhost/ducky-a/web:latest-rollback"]"#, false), (r#"["localhost/a:1","localhost/b:1"]"#, false)] {
            let built = Arc::new(AtomicBool::new(false));
            let now = Arc::clone(&built);
            let hands = fake(
                Box::new(move |args| {
                    Ok(match args[0].as_str() {
                        "inspect" => if now.load(Ordering::Relaxed) { "new".into() } else { "old".into() },
                        "image" if args[1] == "inspect" => names.to_string(),
                        _ => String::new(),
                    })
                }),
                Box::new(move |_| {
                    built.store(true, Ordering::Relaxed);
                    Ok(())
                }),
            );
            let watch = watch(&root, vec![rule(&root, Act::Rebuild)], &hands, up);
            watch.push(0, saved(&["package.json"]));
            idle(&watch);
            assert_eq!(hands.calls("image rm"), if removed { vec!["image rm old".to_string()] } else { Vec::new() }, "{names}");
        }
        // A failed build keeps the image and says why.
        let hands = fake(Box::new(|_| Ok("old".into())), Box::new(|_| Err("npm ERR! missing".into())));
        let failed = watch(&root, vec![rule(&root, Act::Rebuild)], &hands, up);
        failed.push(0, saved(&["package.json"]));
        idle(&failed);
        assert!(hands.calls("image rm").is_empty());
        let log = held(&failed.log).clone();
        assert_eq!((&log[0]["ok"], &log[0]["error"]), (&json!(false), &json!("npm ERR! missing")));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_stack_down_ends_its_watch() {
        let root = folder("down");
        let digest = Arc::new(Mutex::new(up()));
        let now = Arc::clone(&digest);
        let watch = watch(&root, vec![rule(&root, Act::Sync)], &quiet(), move || held(&now).clone());
        let (me, (done, ended)) = (Arc::clone(&watch), mpsc::channel());
        std::thread::spawn(move || done.send(me.follow()));
        assert!(ended.recv_timeout(Duration::from_millis(700)).is_err(), "it follows while the stack is up");
        *held(&digest) = None;
        assert_eq!(ended.recv_timeout(Duration::from_secs(10)), Ok(End::Over));
        *held(&digest) = Some("d2".into());
        assert_eq!(watch.follow(), End::Changed, "a new copy of the stack: its rules are read again");
        *held(&digest) = up();
        watch.off.store(true, Ordering::Relaxed);
        assert_eq!(watch.follow(), End::Over);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_file_saved_before_the_first_look_is_a_change() {
        let root = folder("early");
        let file = root.join("web").join("src").join("page.txt");
        std::fs::write(&file, "first").unwrap();
        let hands = quiet();
        let watch = watch(&root, vec![rule(&root, Act::Sync), Rule { initial_sync: true, ..rule(&root, Act::Sync) }], &hands, up);
        let start = starting_point(&watch.rules, &root);
        assert!(start[0].is_some() && start[1].is_none(), "an initial sync compares every file itself");
        *held(&watch.start) = vec![start[0].clone(), start[0].clone()];
        std::fs::write(&file, "second page").unwrap();
        let me = Arc::clone(&watch);
        let following = std::thread::spawn(move || me.follow());
        let until = Instant::now() + Duration::from_secs(10);
        while hands.calls("cp ").is_empty() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        watch.off.store(true, Ordering::Relaxed);
        assert_eq!(following.join().unwrap(), End::Over);
        assert!(!hands.calls("cp ").is_empty(), "the save was lost");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_copy_folder_is_where_podmans_client_sees_it() {
        use vm::engine::Os;
        let (data, sandboxes) = (Path::new("/data"), Path::new("/data/sandboxes"));
        assert_eq!(scratch_for(Os::Windows, data, sandboxes), data.join("vm").join("watch"));
        assert!(scratch_for(Os::Linux, data, sandboxes).starts_with(sandboxes), "the VM's only mount");
    }

    #[test]
    fn a_rule_on_one_file_fills_exactly_its_target() {
        let root = folder("one");
        std::fs::write(root.join("nginx.conf"), "x").unwrap();
        let one = Watched::new(Rule { path: root.join("nginx.conf"), target: "/etc/nginx/nginx.conf".into(), ..rule(&root, Act::Sync) });
        assert_eq!(one.place("nginx.conf"), ("/etc/nginx/".to_string(), "nginx.conf".to_string()));
        assert_eq!(look(&one, &root).unwrap().keys().collect::<Vec<_>>(), ["nginx.conf"]);
        let _ = std::fs::remove_dir_all(&root);
    }
}
