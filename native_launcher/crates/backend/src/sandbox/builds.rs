//! `sandbox_image_build(context, tag, dockerfile="", timeout_s=1800, no_cache=false)` (S7.2):
//! the request is checked against the calling chat's sandbox here, then `vm::build` runs
//! `podman build` in Ducky's Linux VM. `podman build` reads the context there, outside
//! the walls, so a context holding a link or junction that leads out of the sandbox is
//! refused by name.
//!
//! Build history (S7.21): every build is recorded per chat (owner, context and its input
//! fingerprint, target, platform, builder version, source revision, job id, times, result,
//! stages with cache status, the failed stage, the rollback image). History is bounded by
//! age, count and bytes; stage logs are kept for the newest builds only, cache counts for
//! all. A retry shows which inputs changed since the last build of that context.
//! Build-argument values and registry secrets are never stored (`vm::build::clean`).
//!
//! Interfaces handed in by their owners: the engine and owner (S6.4), `to_box` (the path
//! the VM sees, `vm::mcp_session::box_path`) and `bases_ok` (S7.18, permitted base images).
//! Compose builds (S7.x) reuse `begin`/`finish` with their checked context.

#![allow(clippy::disallowed_methods)] // sync code only (no async fn here): async callers wrap it in spawn_blocking

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, UNIX_EPOCH};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::vm::build::cache::Asker;
use super::vm::build::{contexts, output};
use super::{build_checks, build_insight, net_rules, paths};
use super::vm::build::{self as vm_build, Options, Run, Spec, DEFAULT_TIMEOUT};
use super::vm::{Engine, OperationKey, OwnerKey, MAX_JOB_TIMEOUT};

pub const TOOL: &str = "sandbox_image_build";
pub const MAX_ENTRIES: usize = 50_000;
pub const TOO_BIG: &str = "The build context is too big.";
pub const NO_VM: &str = "Building images needs Ducky's Linux VM, and it isn't set up on this PC.";

/// History limits per chat.
pub const KEEP_DAYS: f64 = 30.0;
pub const KEEP_BUILDS: usize = 50;
pub const KEEP_BYTES: usize = 1 << 20;
/// Stage logs are kept for this many newest builds; cache counts for every kept build.
pub const KEEP_LOGS: usize = 10;
/// Input files listed by name (changes shown on retry); the digest always covers all.
pub const LISTED_INPUTS: usize = 2000;
const CHANGES_SHOWN: usize = 50;

/// The Allow card's line.
pub fn allow_card(context: &str) -> String {
    format!("Build a Docker image from {context}")
}

#[derive(Debug, PartialEq)]
pub struct Request {
    pub context: PathBuf,
    pub tag: String,
    pub dockerfile: Option<PathBuf>,
    pub timeout: Duration,
    pub no_cache: bool,
    /// The Dockerfile's stage to stop at.
    pub target: Option<String>,
    pub options: Options,
}

/// The tool's own arguments beside the option fields.
const OWN_FIELDS: &[&str] = &["context", "tag", "dockerfile", "timeout_s", "no_cache"];
/// What the tool layer and the tab's form send along. [`parse`] reads `cache`, `platform` and
/// `target`; the others change nothing.
const CARRIED_FIELDS: &[&str] = &["pretty", "conv_id", "chat_id", "request_id", "retry_of", "cache", "platform", "target"];
/// The key an agent means with `ssh: true`: the one the person saved.
pub const DEFAULT_KEY: &str = "default";

/// A saved secret's or key's name. A value (`npm=abc`) is never one.
fn saved_name_ok(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && name.starts_with(|c: char| c.is_ascii_alphanumeric()) && name.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

/// The option fields of a build request, read and checked. The fields are `Options`' own, flat
/// beside `context` and `tag`; a field nobody knows is refused, never dropped in silence.
fn parse_options(args: &Value) -> Result<Options, String> {
    let Some(args) = args.as_object() else { return Ok(Options::default()) };
    let known = serde_json::to_value(Options::default()).map_err(|error| error.to_string())?;
    let mut given = serde_json::Map::new();
    for (key, value) in args {
        if known.get(key).is_some() {
            if !value.is_null() {
                given.insert(key.clone(), value.clone());
            }
        } else if !OWN_FIELDS.contains(&key.as_str()) && !CARRIED_FIELDS.contains(&key.as_str()) {
            return Err(format!("A build has no field '{key}'; nothing ran."));
        }
    }
    // An agent says only whether to use the saved key; the tab names it.
    match given.get("ssh") {
        Some(Value::Bool(true)) => drop(given.insert("ssh".into(), json!(DEFAULT_KEY))),
        Some(Value::Bool(false)) => drop(given.remove("ssh")),
        Some(Value::String(name)) if name.trim().is_empty() => drop(given.remove("ssh")),
        _ => {}
    }
    if given.get("cache_repo").and_then(Value::as_str).is_some_and(|repo| repo.trim().is_empty()) {
        given.remove("cache_repo");
    }
    // Which field is wrong, never its content: a secret's value may stand in it.
    for (key, value) in &given {
        if serde_json::from_value::<Options>(json!({ key.as_str(): value })).is_err() {
            return Err(format!("The build's '{key}' has the wrong form; nothing ran."));
        }
    }
    let mut options: Options = serde_json::from_value(Value::Object(given)).map_err(|_| "The build's options have the wrong form; nothing ran.".to_string())?;

    if !options.secrets.iter().all(|name| saved_name_ok(name)) {
        return Err("secrets takes the names of saved secrets (letters, digits, '.', '_' and '-'), never a value. Save the secret in the Sandbox tab, then name it.".into());
    }
    // The name of a file the person picked, so spaces and any letters are fine.
    if options.ssh.as_deref().is_some_and(|name| name.len() > 255 || name.contains(['/', '\\', '\n', '\0'])) {
        return Err("ssh takes the name of a saved key, never a path or the key itself. Save the key in the Sandbox tab first.".into());
    }
    if let Some(repo) = &options.cache_repo {
        vm_build::cache::check_repo(repo)?;
    }
    if let Some(platform) = args.get("platform").and_then(Value::as_str).map(str::trim).filter(|p| !p.is_empty()) {
        options.platforms.push(platform.into());
    }
    vm_build::platforms::args(&options)?;
    for list in [&mut options.secrets, &mut options.platforms] {
        let mut seen = std::collections::BTreeSet::new();
        list.retain(|item| seen.insert(item.clone()));
    }
    Ok(options)
}

/// `ssh: true` means the key the person saved: the one named `default`, else the only one.
pub(super) fn saved_key(asked: Option<String>, saved: &[String]) -> Result<Option<String>, String> {
    let Some(name) = asked else { return Ok(None) };
    if name != DEFAULT_KEY || saved.contains(&name) {
        return Ok(Some(name));
    }
    match saved {
        [only] => Ok(Some(only.clone())),
        [] => Err("There is no saved SSH key. The person picks one in the Sandbox tab's Builds page.".into()),
        many => Err(format!("There are several saved SSH keys ({}): a build with a key is started in the Sandbox tab's Builds page, where one is picked.", many.join(", "))),
    }
}

/// A path the caller gave: relative to the chat's sandbox folder, and inside it (links resolved).
fn inside(sandbox: &Path, conv_id: &str, given: &str, what: &str) -> Result<PathBuf, String> {
    let path = Path::new(given);
    let path = if path.is_absolute() { path.to_path_buf() } else { sandbox.join(path) };
    if !paths::is_sandbox_path(&path, conv_id) {
        return Err(format!("The {what} '{given}' is outside this chat's sandbox."));
    }
    Ok(path)
}

/// Reads and checks the tool's arguments; nothing runs.
pub fn parse(args: &Value, sandbox: &Path, conv_id: &str) -> Result<Request, String> {
    let text = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or("").trim().to_string();
    let (context, tag, dockerfile) = (text("context"), text("tag"), text("dockerfile"));
    if context.is_empty() {
        return Err("context is required: the folder to build, inside this sandbox.".into());
    }
    if !vm_build::tag_ok(&tag) {
        return Err(format!("'{tag}' is not an image tag: lowercase letters, digits, '.', '_' and '-', then an optional ':version'."));
    }
    let context = inside(sandbox, conv_id, &context, "context")?;
    if !context.is_dir() {
        return Err(format!("The context '{}' is not a folder.", context.display()));
    }
    let dockerfile = if dockerfile.is_empty() {
        None
    } else {
        let file = inside(sandbox, conv_id, &dockerfile, "dockerfile")?;
        if !file.is_file() {
            return Err(format!("The dockerfile '{}' is not a file.", file.display()));
        }
        Some(file)
    };
    let seconds = args.get("timeout_s").and_then(Value::as_f64).unwrap_or(DEFAULT_TIMEOUT.as_secs_f64());
    if !(seconds > 0.0 && seconds <= MAX_JOB_TIMEOUT.as_secs_f64()) {
        return Err(format!("timeout_s must be above 0 and at most {}.", MAX_JOB_TIMEOUT.as_secs()));
    }
    let no_cache = args.get("no_cache").and_then(Value::as_bool).unwrap_or(false) || text("cache") == "no_cache";
    let options = parse_options(args)?;
    let target = Some(text("target")).filter(|target| !target.is_empty());
    if target.as_deref().is_some_and(|target| !saved_name_ok(target)) {
        return Err("target is the name of a stage in the Dockerfile (letters, digits, '.', '_' and '-').".into());
    }
    Ok(Request { context, tag, dockerfile, timeout: Duration::from_secs_f64(seconds), no_cache, target, options })
}

/// Walks the context without following links; a link or junction whose target is outside
/// this chat's sandbox is refused by name. Stops at `MAX_ENTRIES`.
pub fn links_stay_inside(context: &Path, conv_id: &str) -> Result<(), String> {
    walk(context, conv_id, MAX_ENTRIES)
}

fn walk(context: &Path, conv_id: &str, cap: usize) -> Result<(), String> {
    let (mut seen, mut folders) = (0usize, vec![context.to_path_buf()]);
    while let Some(folder) = folders.pop() {
        let entries = std::fs::read_dir(&folder).map_err(|error| format!("Can't read '{}': {error}", folder.display()))?;
        for entry in entries.flatten() {
            seen += 1;
            if seen > cap {
                return Err(TOO_BIG.into());
            }
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
            // Rust reports Windows junctions as links too.
            if meta.file_type().is_symlink() {
                // The resolved link, and its written target for one that points nowhere yet.
                let written = std::fs::read_link(&path).map(|target| folder.join(target));
                let leaves = !paths::is_sandbox_path(&path, conv_id) || written.is_ok_and(|target| !paths::is_sandbox_path(&target, conv_id));
                if leaves {
                    let rel = path.strip_prefix(context).unwrap_or(&path);
                    return Err(format!("The build context holds a link that leads out of the sandbox: {}", rel.display()));
                }
            } else if meta.is_dir() {
                folders.push(path);
            }
        }
    }
    Ok(())
}

/// The Dockerfile podman will read: the one given, else the context's Containerfile or Dockerfile.
pub fn dockerfile_text(req: &Request) -> String {
    let candidates = match &req.dockerfile {
        Some(file) => vec![file.clone()],
        None => vec![req.context.join("Containerfile"), req.context.join("Dockerfile")],
    };
    candidates.iter().find_map(|file| std::fs::read_to_string(file).ok()).unwrap_or_default()
}

// ---------------------------------------------------------------- inputs

/// `.containerignore` (else `.dockerignore`) patterns as (regex, negated), last match wins.
// ponytail: `*`, `**`, `?` and `!`; character classes and escapes are matched literally.
fn ignore_rules(context: &Path) -> Vec<(Regex, bool)> {
    let text = std::fs::read_to_string(context.join(".containerignore")).or_else(|_| std::fs::read_to_string(context.join(".dockerignore"))).unwrap_or_default();
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(|line| {
            let (negated, pattern) = line.strip_prefix('!').map_or((false, line), |rest| (true, rest));
            let pattern = pattern.trim().trim_start_matches("./").trim_matches('/');
            let mut re = String::from("^");
            let mut chars = pattern.chars().peekable();
            while let Some(c) = chars.next() {
                match c {
                    '*' if chars.peek() == Some(&'*') => {
                        chars.next();
                        re.push_str(".*");
                    }
                    '*' => re.push_str("[^/]*"),
                    '?' => re.push_str("[^/]"),
                    other => re.push_str(&regex::escape(&other.to_string())),
                }
            }
            re.push_str("(/.*)?$");
            Regex::new(&re).ok().map(|re| (re, negated))
        })
        .collect()
}

fn ignored(rules: &[(Regex, bool)], rel: &str) -> bool {
    rules.iter().rev().find(|(re, _)| re.is_match(rel)).is_some_and(|(_, negated)| !negated)
}

/// What a build reads, fingerprinted: a digest over every non-ignored file, and per-file
/// fingerprints for the first `LISTED_INPUTS` (so a retry can name what changed).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Inputs {
    pub digest: String,
    pub files: BTreeMap<String, String>,
    /// False when there were more files than `LISTED_INPUTS`.
    pub complete: bool,
}

// ponytail: size + modified time, not contents; hash contents if touched-but-equal files matter.
pub fn inputs(context: &Path) -> Inputs {
    let rules = ignore_rules(context);
    let (mut all, mut folders) = (Vec::<(String, String)>::new(), vec![context.to_path_buf()]);
    while let Some(folder) = folders.pop() {
        let Ok(entries) = std::fs::read_dir(&folder) else { continue };
        for entry in entries.flatten().take(MAX_ENTRIES) {
            let path = entry.path();
            let rel = path.strip_prefix(context).unwrap_or(&path).to_string_lossy().replace('\\', "/");
            if ignored(&rules, &rel) {
                continue;
            }
            let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
            if meta.is_dir() {
                folders.push(path);
                continue;
            }
            let modified = meta.modified().ok().and_then(|at| at.duration_since(UNIX_EPOCH).ok()).map_or(0, |at| at.as_nanos());
            let print = Sha256::digest(format!("{}:{modified}", meta.len()));
            all.push((rel, print.iter().take(6).map(|b| format!("{b:02x}")).collect()));
        }
    }
    all.sort();
    let mut digest = Sha256::new();
    for (rel, print) in &all {
        digest.update(format!("{rel}\0{print}\n"));
    }
    let complete = all.len() <= LISTED_INPUTS;
    Inputs { digest: digest.finalize().iter().take(16).map(|b| format!("{b:02x}")).collect(), files: all.into_iter().take(LISTED_INPUTS).collect(), complete }
}

/// What changed between two fingerprints of the same context, for a retry.
pub fn changes(before: &Inputs, now: &Inputs) -> Vec<String> {
    if before.digest == now.digest {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (rel, print) in &now.files {
        match before.files.get(rel) {
            None => out.push(format!("added {rel}")),
            Some(old) if old != print => out.push(format!("changed {rel}")),
            _ => {}
        }
    }
    out.extend(before.files.keys().filter(|rel| !now.files.contains_key(*rel)).map(|rel| format!("removed {rel}")));
    if out.is_empty() || !before.complete || !now.complete {
        out.push("other files changed (too many files to list them all)".into());
    }
    if out.len() > CHANGES_SHOWN {
        let more = out.len() - CHANGES_SHOWN;
        out.truncate(CHANGES_SHOWN);
        out.push(format!("… {more} more"));
    }
    out
}

/// The commit the context is at, when it sits in a git checkout inside the sandbox.
pub fn revision(context: &Path, sandbox: &Path) -> Option<String> {
    let mut folder = context.to_path_buf();
    let dot_git = loop {
        let candidate = folder.join(".git");
        if candidate.exists() {
            break candidate;
        }
        if !folder.pop() || !folder.starts_with(sandbox) {
            return None;
        }
    };
    let git_dir = if dot_git.is_dir() {
        dot_git
    } else {
        let text = std::fs::read_to_string(&dot_git).ok()?;
        let target = PathBuf::from(text.trim().strip_prefix("gitdir:")?.trim());
        if target.is_absolute() { target } else { dot_git.parent()?.join(target) }
    };
    let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let head = head.trim();
    let sha = match head.strip_prefix("ref:") {
        None => head.to_string(),
        Some(name) => {
            let name = name.trim();
            let common = std::fs::read_to_string(git_dir.join("commondir")).ok().map_or(git_dir.clone(), |dir| git_dir.join(dir.trim()));
            [&git_dir, &common]
                .iter()
                .find_map(|dir| std::fs::read_to_string(dir.join(name)).ok())
                .or_else(|| {
                    let packed = std::fs::read_to_string(common.join("packed-refs")).ok()?;
                    packed.lines().find(|line| line.ends_with(&format!(" {name}"))).map(|line| line[..40.min(line.len())].to_string())
                })?
                .trim()
                .to_string()
        }
    };
    (sha.len() == 40 && sha.chars().all(|c| c.is_ascii_hexdigit())).then_some(sha)
}

// ---------------------------------------------------------------- history

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StageRecord {
    pub name: String,
    pub steps: usize,
    pub cached: usize,
    pub built: usize,
    /// Steps the builder said nothing about.
    pub unknown: usize,
    /// Cleared once the build is older than the newest `KEEP_LOGS`.
    pub log: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub id: u64,
    pub chat: String,
    pub context: String,
    pub inputs: Inputs,
    /// The image the build is for (`ducky-<short>/<tag>`).
    pub target: String,
    pub platform: String,
    pub builder: String,
    pub revision: Option<String>,
    pub job: String,
    pub no_cache: bool,
    pub started: f64,
    pub seconds: f64,
    /// `running`, `succeeded`, `failed` or `cancelled`.
    pub result: String,
    pub error: Option<String>,
    pub failed_stage: Option<String>,
    /// Empty when the builder printed no stages (`stages_known` false).
    pub stages: Vec<StageRecord>,
    pub stages_known: bool,
    pub image_id: Option<String>,
    /// The previous image's tag, kept for rollback and counted as in use by cleanup.
    pub rollback: Option<String>,
    pub warnings: Vec<String>,
    pub changes: Vec<String>,
    /// What the build was asked for, by name (never a secret's value): a retry sends it again.
    #[serde(default)]
    pub options: Options,
    /// `context`, `dockerfile`, `target` and `tag` as a new request says them: paths inside the
    /// sandbox, the tag without the chat's part. Empty for a build from before this Ducky.
    #[serde(default)]
    pub asked: BTreeMap<String, String>,
    /// What a build without an image left: `work/dist, 3 files, 9 MB`.
    #[serde(default)]
    pub files: Option<String>,
}

/// The Builds page's `BuildRequest` of a recorded build: what a retry sends. Every choice is
/// there by name; a secret's value was never recorded.
pub fn request_again(record: &Record) -> Value {
    let asked = |key: &str, else_: &str| record.asked.get(key).cloned().unwrap_or_else(|| else_.to_string());
    let mut out = json!({
        "context": asked("context", &record.context),
        "dockerfile": asked("dockerfile", ""),
        "target": asked("target", ""),
        "platform": "",
        "tag": asked("tag", &record.target),
        "cache": if record.no_cache { "no_cache" } else { "normal" },
    });
    let (none, chosen) = (json!(Options::default()), json!(record.options));
    for (key, value) in chosen.as_object().into_iter().flatten().filter(|(key, value)| none[key.as_str()] != **value) {
        out[key.as_str()] = value.clone();
    }
    out
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct History {
    pub last_id: u64,
    pub records: Vec<Record>,
}

static HISTORY_LOCK: Mutex<()> = Mutex::new(());

/// Jobs of the builds this backend is running. A `running` record whose job isn't here was
/// started by a backend that stopped before it finished: it reads (and is saved) as interrupted.
static LIVE: Mutex<std::collections::BTreeSet<String>> = Mutex::new(std::collections::BTreeSet::new());

fn live() -> std::sync::MutexGuard<'static, std::collections::BTreeSet<String>> {
    LIVE.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// `running` records no build of this backend owns: interrupted, one outcome, never running again.
fn settle(hist: &mut History) {
    let live = live();
    for record in hist.records.iter_mut().filter(|r| r.result == "running" && !live.contains(&r.job)) {
        record.result = "interrupted".into();
        record.error = Some("Ducky stopped before this build finished; the previous image keeps its tag. Build again.".into());
    }
}

pub fn history_path(conv_id: &str) -> Result<PathBuf, String> {
    Ok(crate::app_data_dir().join("sandbox-builds").join(format!("{}.json", paths::valid_conv(conv_id)?)))
}

/// Every chat with a build history on this PC (the Builds page with no chat asked).
pub fn chats() -> Vec<String> {
    let dir = crate::app_data_dir().join("sandbox-builds");
    let mut out: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.strip_suffix(".json").map(String::from))
        .filter(|chat| paths::valid_conv(chat).is_ok())
        .collect();
    out.sort();
    out
}

/// The chat's build history (empty when it has none or the file is unreadable). A running
/// build shows the stages and lines it has so far.
pub fn history(conv_id: &str) -> History {
    let mut hist = {
        // A build that ends leaves `live` before its end is in the file: read in between, a
        // finished build was "interrupted". `update` does both under this lock.
        let _held = HISTORY_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut hist = load(conv_id);
        settle(&mut hist);
        hist
    };
    show_lines(conv_id, &mut hist, &["running", "interrupted"]);
    hist
}

fn load(conv_id: &str) -> History {
    history_path(conv_id).ok().and_then(|path| std::fs::read(path).ok()).and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default()
}

/// Backend startup: builds the last backend left `running` are written as interrupted, once,
/// so the file (and whoever reads it) never shows a build nobody runs.
pub fn settle_all() {
    for chat in chats() {
        if load(&chat).records.iter().any(|r| r.result == "running") {
            let _ = update(&chat, |_| ());
        }
    }
}

/// Load, change and save the chat's history under one lock; write-then-rename.
pub fn update<T>(conv_id: &str, change: impl FnOnce(&mut History) -> T) -> Result<T, String> {
    let _held = HISTORY_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let path = history_path(conv_id)?;
    let mut hist = load(conv_id);
    settle(&mut hist);
    // A build its backend left behind keeps what it had said.
    show_lines(conv_id, &mut hist, &["interrupted"]);
    let out = change(&mut hist);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec(&hist).map_err(|error| error.to_string())?).map_err(|error| error.to_string())?;
    std::fs::rename(&tmp, &path).map_err(|error| error.to_string())?;
    Ok(out)
}

// ---------------------------------------------------------------- a running build's lines

/// The newest lines a build keeps, in memory and on disk.
pub const LOG_LINES: usize = 2000;
/// New lines reach the disk at most this often.
const SAVE_EVERY: Duration = Duration::from_millis(500);

/// One line of a build's output, masked before it got here (`vm::build::Feed`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Line {
    /// Counts from 0 over the whole build; a reader's cursor.
    pub n: u64,
    /// Unix seconds.
    pub at: f64,
    /// `STEP 4/9`: step 4 of 9 of its stage; 0 before the first step.
    pub step: u32,
    pub of: u32,
    pub text: String,
}

/// What [`lines_after`] answers.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Lines {
    pub lines: Vec<Line>,
    /// The cursor for the next call.
    pub next: u64,
    /// Lines between the cursor and the first one here are gone (more than [`LOG_LINES`]).
    pub missed: bool,
}

#[derive(Default)]
struct Log {
    lines: VecDeque<Line>,
    next: u64,
    step: (u32, u32),
    unsaved: usize,
    in_file: usize,
}

impl Log {
    fn push(&mut self, text: &str) {
        self.step = vm_build::step_of(text).unwrap_or(self.step);
        self.lines.push_back(Line { n: self.next, at: paths::now(), step: self.step.0, of: self.step.1, text: text.into() });
        self.next += 1;
        self.unsaved += 1;
        if self.lines.len() > LOG_LINES {
            self.lines.pop_front();
        }
    }
}

/// The logs of the builds this backend is running, by job.
static LOGS: Mutex<BTreeMap<String, Arc<Mutex<Log>>>> = Mutex::new(BTreeMap::new());

fn held<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// `sandbox-builds/<chat>/`: one file of lines per build, beside the chat's history.
fn log_dir(conv_id: &str) -> Result<PathBuf, String> {
    Ok(crate::app_data_dir().join("sandbox-builds").join(paths::valid_conv(conv_id)?))
}

fn log_file(dir: &Path, id: u64) -> PathBuf {
    dir.join(format!("{id}.jsonl"))
}

/// Writes the lines that came since the last save: added at the file's end, or the kept ones
/// written anew once the file holds twice as many. The log isn't locked while the disk works.
fn save_log(log: &Mutex<Log>, file: &Path) -> std::io::Result<()> {
    use std::io::Write;
    let (text, anew) = {
        let mut log = held(log);
        if log.unsaved == 0 {
            return Ok(());
        }
        let anew = log.in_file == 0 || log.in_file + log.unsaved > 2 * LOG_LINES;
        let count = if anew { log.lines.len() } else { log.unsaved.min(log.lines.len()) };
        let skip = log.lines.len() - count;
        let text: String = log.lines.iter().skip(skip).filter_map(|line| serde_json::to_string(line).ok()).map(|line| line + "\n").collect();
        log.in_file = if anew { count } else { log.in_file + count };
        log.unsaved = 0;
        (text, anew)
    };
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    if anew {
        let tmp = file.with_extension("tmp");
        std::fs::write(&tmp, text)?;
        return std::fs::rename(&tmp, file);
    }
    std::fs::OpenOptions::new().append(true).create(true).open(file)?.write_all(text.as_bytes())
}

/// Every kept line of build `id`: from memory while it runs here, else from its file.
fn kept_lines(conv_id: &str, id: u64) -> Vec<Line> {
    let live = held(&LOGS).get(&job_id(conv_id, id)).cloned();
    if let Some(log) = live {
        return held(&log).lines.iter().cloned().collect();
    }
    let text = log_dir(conv_id).ok().and_then(|dir| std::fs::read_to_string(log_file(&dir, id)).ok()).unwrap_or_default();
    // A last line cut by a stop is no line.
    let mut lines: Vec<Line> = text.lines().filter_map(|line| serde_json::from_str(line).ok()).collect();
    lines.drain(..lines.len().saturating_sub(LOG_LINES));
    lines
}

/// `sandbox_build_watch`'s new lines: those of build `id` from `cursor` on (0: from the start).
pub fn lines_after(conv_id: &str, id: u64, cursor: u64) -> Lines {
    let kept = kept_lines(conv_id, id);
    let next = kept.last().map_or(cursor, |line| line.n + 1);
    let missed = kept.first().is_some_and(|line| line.n > cursor);
    Lines { lines: kept.into_iter().filter(|line| line.n >= cursor).collect(), next, missed }
}

fn stage_records(stages: &[vm_build::Stage]) -> Vec<StageRecord> {
    stages
        .iter()
        .map(|stage| {
            let (cached, built, unknown) = stage.cache();
            StageRecord { name: stage.name.clone(), steps: stage.steps.len(), cached, built, unknown, log: stage.log.clone() }
        })
        .collect()
}

/// Gives the records with one of `results` and no stages yet what their lines say so far.
fn show_lines(conv_id: &str, hist: &mut History, results: &[&str]) {
    for record in hist.records.iter_mut().filter(|r| r.stages.is_empty() && results.contains(&r.result.as_str())) {
        let text: String = kept_lines(conv_id, record.id).into_iter().map(|line| line.text + "\n").collect();
        record.stages = stage_records(&vm_build::parse_stages(&text));
        record.stages_known = !record.stages.is_empty();
    }
}

/// Drops the line files of all but the newest [`KEEP_LOGS`] builds.
fn drop_old_logs(dir: &Path, newest: u64) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let id = entry.file_name().to_str().and_then(|name| name.strip_suffix(".jsonl")?.parse::<u64>().ok());
        if id.is_some_and(|id| id + KEEP_LOGS as u64 <= newest) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Runs `build` with a feed whose lines go to build `id`'s log: readable at once, on disk at
/// most twice a second and once more at the end.
fn with_log(conv_id: &str, id: u64, dir: &Path, build: impl FnOnce(Arc<vm_build::Feed>) -> Run) -> Run {
    let job = job_id(conv_id, id);
    let log = Arc::new(Mutex::new(Log::default()));
    held(&LOGS).insert(job.clone(), Arc::clone(&log));
    let fed = Arc::clone(&log);
    let of = job.clone();
    let feed = vm_build::Feed::new(move |line| {
        held(&fed).push(line);
        build_insight::line(&of, line);
    });
    let file = log_file(dir, id);
    let run = std::thread::scope(|scope| {
        let (running, ended) = mpsc::channel::<()>();
        scope.spawn(|| {
            let ended = ended;
            loop {
                let more = matches!(ended.recv_timeout(SAVE_EVERY), Err(RecvTimeoutError::Timeout));
                // A full disk costs the file, never the build: the lines stay readable in memory.
                let _ = save_log(&log, &file);
                if !more {
                    break;
                }
            }
        });
        let run = build(feed);
        drop(running);
        run
    });
    held(&LOGS).remove(&job);
    drop_old_logs(dir, id);
    run
}

/// Records a build before it starts; answers its id. `changes` are filled from the last
/// build of the same context.
pub fn begin(hist: &mut History, mut record: Record) -> u64 {
    hist.last_id += 1;
    record.id = hist.last_id;
    record.result = "running".into();
    if let Some(before) = hist.records.iter().rev().find(|r| r.context == record.context) {
        record.changes = changes(&before.inputs, &record.inputs);
    }
    hist.records.push(record);
    hist.last_id
}

/// Records how build `id` ended.
pub fn finish(hist: &mut History, id: u64, run: &Run) {
    let Some(record) = hist.records.iter_mut().find(|r| r.id == id) else { return };
    record.seconds = run.seconds;
    record.result = if run.cancelled { "cancelled" } else if run.error.is_some() { "failed" } else { "succeeded" }.into();
    record.error = run.error.clone();
    record.failed_stage = run.failed_stage().map(String::from);
    record.stages_known = !run.stages.is_empty();
    record.stages = stage_records(&run.stages);
    record.image_id = run.image_id.clone();
    record.rollback = run.rollback.clone();
    record.warnings.extend(run.notes.iter().cloned());
}

/// Keeps history within `KEEP_DAYS`, `KEEP_BUILDS` and `KEEP_BYTES`. Stage logs go first
/// (newest `KEEP_LOGS` keep theirs); cache counts stay with every kept record. Per-file
/// inputs are kept only on the newest record of each context (the one a retry compares to).
pub fn prune(hist: &mut History, now: f64) {
    hist.records.retain(|r| now - r.started <= KEEP_DAYS * 86_400.0);
    let extra = hist.records.len().saturating_sub(KEEP_BUILDS);
    hist.records.drain(..extra);
    let count = hist.records.len();
    let mut newest_of_context = std::collections::HashSet::new();
    for (i, record) in hist.records.iter_mut().enumerate().rev() {
        if i + KEEP_LOGS < count {
            record.stages.iter_mut().for_each(|stage| stage.log.clear());
        }
        if !newest_of_context.insert(record.context.clone()) {
            record.inputs.files.clear();
        }
    }
    while hist.records.len() > 1 && serde_json::to_vec(hist).map_or(0, |bytes| bytes.len()) > KEEP_BYTES {
        hist.records.remove(0);
    }
}

/// Images cleanup must keep: each rollback tag still recorded.
pub fn referenced_images(hist: &History) -> Vec<String> {
    let mut out: Vec<String> = hist.records.iter().filter_map(|r| r.rollback.clone()).collect();
    out.sort();
    out.dedup();
    out
}

/// A build under the disk watch (`health_watch::big_job`), which stops it before a disk is full.
/// The VM gets this PC's proxy of now first. A test has neither disks nor a VM.
struct DiskWatch {
    held: Option<super::health_watch::Running>,
    build: Arc<Watched>,
}

/// The build the disk watch stops, which may have no job yet when it does.
#[derive(Default)]
struct Watched {
    job: std::sync::OnceLock<OperationKey>,
    /// Why it was stopped; empty when it was not.
    why: Mutex<String>,
}

impl Watched {
    fn stop(&self, engine: Option<&dyn Engine>, why: &str) {
        *held(&self.why) = why.to_string();
        if let (Some(job), Some(engine)) = (self.job.get(), engine) {
            let _ = vm_build::cancel(engine, job);
        }
    }

    /// Its job is known now. A stop that came before is done here.
    fn is(&self, engine: &dyn Engine, job: &str) {
        let job = self.job.get_or_init(|| OperationKey(job.to_string()));
        let stopped = !held(&self.why).is_empty();
        if stopped {
            let _ = vm_build::cancel(engine, job);
        }
    }
}

impl DiskWatch {
    fn begin(machine: super::vm::Machine, tag: &str) -> Result<DiskWatch, String> {
        let mut watch = DiskWatch { held: None, build: Default::default() };
        if cfg!(test) {
            return Ok(watch);
        }
        if let Some(Err(why)) = super::vm::on_own_thread(super::proxy::vm_in_step(machine.clone())) {
            tracing::warn!(target: "sandbox_vm", %why, "the VM's proxy is not this PC's of now");
        }
        let build = Arc::clone(&watch.build);
        let stop = move |text: &str| build.stop(super::vm::production_of(&machine).as_deref(), text);
        // Nothing to tidy: a cancelled build takes its own staging tag away.
        let held = super::health_watch::big_job("build", tag, Box::new(stop), Box::new(|| {}));
        watch.held = Some(held.map_err(|no| format!("{} {}", no["error"].as_str().unwrap_or_default(), no["fix"].as_str().unwrap_or_default()))?);
        Ok(watch)
    }

    /// Why the disk watch stopped it; None when it did not.
    fn stopped_by(&self) -> Option<String> {
        self.held.as_ref().filter(|held| held.stopped()).map(|_| held(&self.build.why).clone())
    }
}

/// Stops the chat's running build `id`.
pub fn cancel(engine: &dyn Engine, conv_id: &str, id: u64) -> Result<(), String> {
    let hist = history(conv_id);
    let record = hist.records.iter().find(|r| r.id == id && r.result == "running").ok_or_else(|| format!("No running build {id} in this chat."))?;
    vm_build::cancel(engine, &OperationKey(record.job.clone()))
}

/// How long the pull of one missing base may take: only a cap, one that goes silent ends by itself.
pub const BASE_PULL_TIMEOUT: Duration = Duration::from_secs(60 * 60);

/// Every `FROM` base the VM doesn't have yet is pulled before the build, through the same
/// registry port (`resolver`, S7.18) and grants as a run's pull: `podman build --pull=never`
/// never fetches, so a fresh store failed every build with "image not known". Each base is
/// named as a run names it (`containers::run_name`): this chat's own build stays local,
/// another chat's is refused. A base built from an argument (`$BASE`) is the builder's. The
/// project's rules hold as for a run: allowed images, and a registry it may reach for a base
/// that isn't there yet.
pub fn fetch_bases(resolver: &dyn super::vm::run_image::Resolver, owner: &OwnerKey, bases: &[String], hist: &History) -> Result<(), String> {
    use super::vm::run_image::{ready_image, RULES};
    for base in bases.iter().filter(|base| !base.contains('$')) {
        let full = super::containers::run_name(owner, base, hist)?;
        ready_image(resolver, &RULES, owner, &owner.sandbox, &full, BASE_PULL_TIMEOUT).map_err(|why| format!("The base image {base} can't be used: {why}"))?;
    }
    Ok(())
}

/// What [`fetch_bases`] doesn't fetch, since a base of that name is here already: a newer one
/// (`pull`), and the ones for other platforms than the VM's own (`host`), which a build with
/// `--pull=never` would not find. Under the same rules; nothing for a build that asks neither.
/// Answers named contexts to add to the build: a base named by its digest, and the list with its
/// platforms that takes its place.
pub fn fetch_more(registry: &super::registry::Registry, owner: &OwnerKey, bases: &[String], hist: &History, options: &Options, host: &str) -> Result<BTreeMap<String, String>, String> {
    fetch_more_ruled(registry, &super::vm::run_image::RULES, owner, bases, hist, options, host)
}

fn fetch_more_ruled(registry: &super::registry::Registry, rules: &super::vm::run_image::Rules, owner: &OwnerKey, bases: &[String], hist: &History, options: &Options, host: &str) -> Result<BTreeMap<String, String>, String> {
    use super::vm::run_image::{ready_image, unresolved_message};
    let mut lists = BTreeMap::new();
    let foreign = !host.is_empty() && options.platforms.iter().any(|platform| platform != host);
    if !foreign && !options.pull {
        return Ok(lists);
    }
    // The VM's own stays under the name too: a run of that image must not get another one.
    let mut platforms = vec![host.to_string()];
    platforms.extend(options.platforms.iter().filter(|platform| *platform != host).cloned());
    for base in bases.iter().filter(|base| !base.contains('$')) {
        let full = super::containers::run_name(owner, base, hist)?;
        let r = super::registry::Reference::parse(&full);
        if r.is_local() {
            continue;
        }
        let unusable = |why: String| format!("The base image {base} can't be used: {why}");
        // Before the pull, not after it: what is off the project's list is never downloaded.
        (rules.listed)(&owner.chat, &full).map_err(unusable)?;
        (rules.may_reach)(&owner.chat, &owner.sandbox, &r.registry).map_err(unusable)?;
        let got = if foreign { registry.pull_platforms(owner, &full, &platforms, BASE_PULL_TIMEOUT) } else { registry.pull_newer(owner, &full).map(|()| None) };
        if let Some(list) = got.map_err(|why| unusable(unresolved_message(&full, &why)))? {
            lists.insert(base.clone(), contexts::stored(&list));
        }
        if !foreign {
            // Another digest now: whether it may run is asked again.
            ready_image(registry, rules, owner, &owner.sandbox, &full, BASE_PULL_TIMEOUT).map_err(unusable)?;
        }
    }
    Ok(lists)
}

fn job_id(conv_id: &str, id: u64) -> String {
    format!("image-build-{conv_id}-{id}")
}

// ---------------------------------------------------------------- the tool

/// The whole tool: checks, permitted bases (S7.18), preflight, the recorded build. Answers
/// `{build, image, output, seconds, stages, cache, previous_image, warnings, changes}`;
/// a failed build is an error naming its build number and stage, still recorded.
/// An agent's build; the tab's own is [`image_build_by`] the person.
pub fn image_build(
    engine: Option<&dyn Engine>,
    owner: &OwnerKey,
    conv_id: &str,
    args: &Value,
    to_box: &dyn Fn(&Path) -> Option<String>,
    bases_ok: &dyn Fn(&[String]) -> Result<(), String>,
) -> Result<Value, String> {
    image_build_by(Asker::Agent, engine, owner, conv_id, args, to_box, bases_ok)
}

/// The project's network rule for what the builder fetches itself, outside the network of the
/// `RUN` steps: each address in an `ADD`, and the shared cache. An open project is asked nothing.
/// Answers what the rule can't see, for the build's notes.
pub fn reached_outside(owner: &OwnerKey, file: Option<&Path>, dockerfile: &str, cache: Option<&str>) -> Result<Vec<String>, String> {
    if net_rules::rules_for(&owner.chat)?.is_open() {
        return Ok(Vec::new());
    }
    if dockerfile.trim().is_empty() {
        return Err("This project has a network rule, and its Dockerfile can't be read as text to check it; nothing was built.".into());
    }
    // Podman runs such a file through the C preprocessor: what is built is not what is read here.
    if file.is_some_and(|file| file.extension().is_some_and(|ending| ending.eq_ignore_ascii_case("in"))) {
        return Err("This project has a network rule, and a Dockerfile that ends in .in can't be checked against it. Use the finished file; nothing was built.".into());
    }
    let may = |host: &str| net_rules::may_reach(&owner.chat, &owner.sandbox, host);
    let mut notes = Vec::new();
    for (line, host) in vm_build::add_hosts(dockerfile)? {
        may(&host).map_err(|why| format!("Line {line}: ADD fetches from {host}. {why} Nothing was built."))?;
        notes.push(format!("Line {line}: {host} is allowed for this project. If it sends the download on to another name, the project's network rule does not see that."));
    }
    if let Some(host) = cache.and_then(|repo| repo.split('/').next()) {
        may(host).map_err(|why| format!("The shared cache is on {host}. {why} Nothing was built."))?;
    }
    Ok(notes)
}

/// The checked text of a Dockerfile in a file no sandbox program can write to: the one in the
/// sandbox could be another one by the time Podman reads it. In the sandboxes' own folder,
/// since a client inside the VM sees no other. Gone on drop.
pub(super) struct CheckedFile(pub(super) PathBuf);

impl CheckedFile {
    pub(super) fn write(text: &str) -> Result<Self, String> {
        let dir = paths::ensure_root()?.join(".ducky-build-checked");
        let file = Self(dir.join(format!("{}.Dockerfile", crate::api::uuid4())));
        std::fs::create_dir_all(&dir).and_then(|()| std::fs::write(&file.0, text)).map_err(|error| format!("The checked Dockerfile could not be written: {error}"))?;
        Ok(file)
    }
}

impl Drop for CheckedFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// [`Record::asked`] of `req`.
fn asked(req: &Request, sandbox: &Path) -> BTreeMap<String, String> {
    let rel = |path: &Path| {
        let rel = path.strip_prefix(sandbox).unwrap_or(path).to_string_lossy().replace('\\', "/");
        if rel.is_empty() { ".".to_string() } else { rel }
    };
    let dockerfile = req.dockerfile.clone().unwrap_or_else(|| build_checks::default_dockerfile(&req.context));
    let mut out = BTreeMap::from([("context", rel(&req.context)), ("dockerfile", rel(&dockerfile)), ("tag", req.tag.clone())].map(|(key, value)| (key.to_string(), value)));
    out.extend(req.target.clone().map(|target| ("target".to_string(), target)));
    out
}

/// What stands under the Dockerfile before a build: what Podman won't do, what to look at in
/// the file, and the stages that will be slow.
fn file_notes(req: &Request, text: &str, platform: &str) -> Vec<String> {
    let mut notes = vm_build::preflight_for(text, platform, &req.options);
    let dockerfile = req.dockerfile.clone().unwrap_or_else(|| build_checks::default_dockerfile(&req.context));
    let targets: Vec<String> = req.target.iter().cloned().collect();
    let checked = build_checks::check_in(text, &build_checks::Place { context: Some(&req.context), dockerfile: Some(&dockerfile), targets: &targets });
    // The two flags that stop a build are said above already.
    notes.extend(checked.notes.iter().filter(|note| !matches!(note.rule, "RunSecurity" | "RunDevice")).map(build_checks::Note::text));
    if checked.stops_in_docker {
        notes.push(build_checks::STOPS_IN_DOCKER.into());
    }
    notes.extend(vm_build::platforms::hints(text, &req.options, platform));
    if !platform.is_empty() && req.options.platforms.iter().any(|wanted| wanted != platform) {
        notes.push(super::emulation::first_use(platform));
    }
    notes
}

/// [`image_build`] with who asked for it: only the person's own build writes a shared cache.
pub fn image_build_by(
    asker: Asker,
    engine: Option<&dyn Engine>,
    owner: &OwnerKey,
    conv_id: &str,
    args: &Value,
    to_box: &dyn Fn(&Path) -> Option<String>,
    bases_ok: &dyn Fn(&[String]) -> Result<(), String>,
) -> Result<Value, String> {
    let sandbox = paths::sandbox_dir(conv_id, false)?;
    let mut req = parse(args, &sandbox, conv_id)?;
    if req.options.ssh.is_some() {
        req.options.ssh = saved_key(req.options.ssh.take(), &vm_build::ssh::Keys::this_ducky().names()?)?;
    }
    // The build's client runs inside the VM and reads the machine's own place for a file
    // (`seen_by_build`); `to_box` names one as the client on this PC reads it, for the files
    // copied out after.
    let mut options = contexts::resolve(&req.options, &contexts::Place { sandbox: &sandbox, conv_id, to_box: &vm_build::seen_by_build, service: &|_| None })?;
    let output = output::parse(&options)?;
    let dest = output::destination(&output, &sandbox, conv_id, &req.context)?;
    let logs = log_dir(conv_id)?;
    let call = vm_build::Call { asker, target: req.target.as_deref(), ..Default::default() };
    // Refused here, before a base is pulled or anything is recorded.
    vm_build::option_args(&options, &owner.chat, &call)?;
    links_stay_inside(&req.context, conv_id)?;
    let dockerfile_text = dockerfile_text(&req);
    let outside = reached_outside(owner, req.dockerfile.as_deref(), &dockerfile_text, options.cache_repo.as_deref())?;
    let bases = vm_build::bases_of(&dockerfile_text, &options);
    bases_ok(&bases)?;
    let engine = engine.ok_or(NO_VM)?;
    // Refused before anything is recorded when a disk is nearly full.
    let running = DiskWatch::begin(engine.which(), &req.tag)?;
    let in_vm = |path: &Path| vm_build::seen_by_build(path).ok_or_else(|| format!("Ducky's Linux VM can't see '{}'.", path.display()));
    let context = in_vm(&req.context)?;
    let checked = if net_rules::rules_for(&owner.chat)?.is_open() { None } else { Some(CheckedFile::write(&dockerfile_text)?) };
    let dockerfile = checked.as_ref().map(|file| file.0.as_path()).or(req.dockerfile.as_deref()).map(in_vm).transpose()?;
    let (builder, platform) = vm_build::builder(engine, owner);
    let lists = fetch_more(super::registry::shared(), owner, &bases, &history(conv_id), &options, &platform)?;
    options.contexts.extend(lists);

    let record = Record {
        chat: owner.chat.clone(),
        context: req.context.to_string_lossy().into_owned(),
        inputs: inputs(&req.context),
        target: vm_build::image_name(owner, &req.tag),
        warnings: file_notes(&req, &dockerfile_text, &platform).into_iter().chain(outside).collect(),
        platform: platform.clone(),
        builder,
        revision: revision(&req.context, &sandbox),
        no_cache: req.no_cache,
        started: paths::now(),
        options: req.options.clone(),
        asked: asked(&req, &sandbox),
        ..Default::default()
    };
    let (id, cancellable) = update(conv_id, |hist| {
        let id = begin(hist, record);
        let job = job_id(conv_id, id);
        live().insert(job.clone());
        // Before anyone can read that it runs.
        let cancellable = vm_build::cancellable(OperationKey(job.clone()));
        hist.records.last_mut().expect("begun").job = job;
        (id, cancellable)
    })?;
    let job = job_id(conv_id, id);
    running.build.is(engine, &job);
    let start = build_insight::Start { job: &job, sandbox: &sandbox, context: &req.context, dockerfile: req.dockerfile.as_deref(), target: req.target.as_deref(), options: &req.options };
    build_insight::begin(engine, owner, &history(conv_id), &start);
    // Asked last: a rule makes sure its gate is up, and the bases have woken the VM by now.
    let network = net_rules::for_build(&owner.chat, &owner.sandbox);
    let dns = if matches!(network, net_rules::BuildNetwork::Helper(_)) { net_rules::build_dns(&owner.chat) } else { None };
    let deliver = |staging: &str| {
        let built = output::Built { output: &output, staging, build: id, platforms: &options.platforms, dest: dest.as_deref(), conv_id };
        output::deliver(engine, owner, &built, to_box)
    };
    let cpus = engine.budget().map_or(0.0, |budget| f64::from(budget.cpus));
    let run = with_log(conv_id, id, &logs, |feed| {
        let spec = Spec {
            tag: &req.tag,
            dockerfile: dockerfile.as_deref(),
            context: &context,
            timeout: req.timeout,
            no_cache: req.no_cache,
            build: id,
            op: OperationKey(job_id(conv_id, id)),
            options: options.clone(),
        };
        let call = vm_build::Call { feed: Some(feed), host: &platform, dockerfile: &dockerfile_text, cpus, network, dns, deliver: Some(&deliver), ..call };
        vm_build::build(engine, owner, &spec, &call)
    });
    let files = run.made.as_ref().map(|made| made.text(&sandbox));
    let record = update(conv_id, |hist| {
        live().remove(&job_id(conv_id, id));
        drop(cancellable);
        finish(hist, id, &run);
        if let Some(record) = hist.records.iter_mut().find(|r| r.id == id) {
            record.files = files;
        }
        let record = hist.records.iter().find(|r| r.id == id).cloned().unwrap_or_default();
        prune(hist, paths::now());
        record
    })?;
    if let Err(why) = build_insight::finish(conv_id, id, &run) {
        tracing::warn!("build {id}: its timing was not saved: {why}");
    }
    if !run.cancelled {
        super::notices::long_job(conv_id, "build", &format!("Build of {}", record.target), record.seconds, run.error.as_deref());
    }

    if let Some(why) = running.stopped_by() {
        return Err(format!("Build {id} was stopped: {why} The previous image, if any, keeps its tag.\n{}", run.output));
    }
    if let Some(error) = &run.error {
        let at = record.failed_stage.as_deref().map(|stage| format!(" at the {stage} stage")).unwrap_or_default();
        let kept = if run.cancelled { "" } else { " The previous image, if any, keeps its tag." };
        return Err(format!("Build {id} {}{at}: {error}{kept}\n{}", record.result, run.output));
    }
    let total = record.stages.iter().fold((0, 0, 0), |(c, b, u), s| (c + s.cached, b + s.built, u + s.unknown));
    Ok(json!({
        "build": id,
        // None when the build was asked for files, or only to run.
        "image": run.image_id.as_ref().map(|_| &record.target),
        "files": record.files,
        "output": run.output,
        "seconds": run.seconds,
        "stages": record.stages.iter().map(|s| json!({"name": s.name, "steps": s.steps, "cached": s.cached, "built": s.built, "unknown": s.unknown})).collect::<Vec<_>>(),
        "cache": if record.stages_known { json!({"cached": total.0, "built": total.1, "unknown": total.2}) } else { json!("unknown") },
        "previous_image": run.rollback,
        "warnings": record.warnings,
        "changes": record.changes,
    }))
}

#[cfg(test)]
mod tests {
    use super::super::vm::build::fake::Podman;
    use super::*;
    use std::cell::RefCell;

    /// A sandbox under the real root whose id starts with `b2e65e88`; removed with its history on drop.
    struct Sbx {
        id: String,
        app: PathBuf,
    }

    impl Sbx {
        fn new() -> Self {
            let id = format!("b2e65e88-build-{}", crate::api::uuid4());
            let app = paths::root().join(&id).join("work").join("app");
            std::fs::create_dir_all(&app).unwrap();
            std::fs::write(app.join("Dockerfile"), "FROM alpine:3.20\nCOPY . /app\n").unwrap();
            Self { id, app }
        }
        fn owner(&self) -> OwnerKey {
            OwnerKey::new(self.id.clone(), self.id.clone())
        }
        fn build(&self, podman: &Podman, args: Value) -> Result<Value, String> {
            image_build(Some(podman), &self.owner(), &self.id, &args, &to_box, &allow_all)
        }
    }

    impl Drop for Sbx {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(paths::root().join(&self.id));
            let _ = std::fs::remove_file(history_path(&self.id).unwrap());
            let _ = std::fs::remove_dir_all(log_dir(&self.id).unwrap());
            let _ = std::fs::remove_dir_all(crate::app_data_dir().join("sandbox-builds").join("insight").join(&self.id));
        }
    }

    fn to_box(path: &Path) -> Option<String> {
        Some(path.to_string_lossy().into_owned())
    }

    fn allow_all(_: &[String]) -> Result<(), String> {
        Ok(())
    }

    fn app() -> Value {
        json!({"context": "work/app", "tag": "app:dev"})
    }

    fn link(link: &Path, target: &Path) {
        #[cfg(windows)]
        assert!(std::process::Command::new("cmd").args(["/C", "mklink", "/J"]).arg(link).arg(target).output().unwrap().status.success());
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).unwrap();
    }

    fn unlink(link: &Path) {
        let _ = std::fs::remove_dir(link);
        let _ = std::fs::remove_file(link);
    }

    const STEPS: &str = "STEP 1/2: FROM alpine:3.20\n--> Using cache 1a2b3c4d\nSTEP 2/2: COPY . /app\n--> 2b3c4d5e\n";

    /// Records what the registry port was asked; `cached` names are on the engine already.
    struct Port {
        cached: Vec<&'static str>,
        asked: RefCell<Vec<String>>,
    }

    impl super::super::vm::run_image::Resolver for Port {
        fn resolve(&self, _: &OwnerKey, image: &str) -> Result<super::super::vm::run_image::Resolved, super::super::vm::run_image::Unresolved> {
            self.asked.borrow_mut().push(format!("resolve {image}"));
            if image.contains("private") {
                return Err(super::super::vm::run_image::Unresolved::NoGrant { registry: "registry.example".into() });
            }
            Ok(super::super::vm::run_image::Resolved { id: "sha256:1".into(), cached: self.cached.contains(&image) })
        }
        fn pull(&self, _: &OwnerKey, image: &str, _: &super::super::vm::run_image::Resolved, _: Duration) -> Result<(), super::super::vm::run_image::Unresolved> {
            self.asked.borrow_mut().push(format!("pull {image}"));
            Ok(())
        }
    }

    #[test]
    fn a_missing_base_is_pulled_first() {
        let owner = OwnerKey::new("b2e65e88-x", "b2e65e88-x");
        let hist = History { last_id: 1, records: vec![Record { target: "ducky-b2e65e88/base:1".into(), result: "succeeded".into(), ..Record::default() }] };
        let port = Port { cached: vec!["localhost/ducky-b2e65e88/base:1", "docker.io/library/debian:12"], asked: RefCell::new(Vec::new()) };
        let bases: Vec<String> = ["alpine:3.20", "debian:12", "base:1", "${BASE}"].map(String::from).into();
        fetch_bases(&port, &owner, &bases, &hist).unwrap();
        // Only the base the engine lacks is pulled; the chat's own image stays local; `$` is the builder's.
        assert_eq!(
            *port.asked.borrow(),
            ["resolve docker.io/library/alpine:3.20", "pull docker.io/library/alpine:3.20", "resolve docker.io/library/debian:12", "resolve localhost/ducky-b2e65e88/base:1"]
        );
        // Same rules as a run: another chat's image and a private one without a grant are refused.
        assert!(fetch_bases(&port, &owner, &["ducky-0123abcd/base:1".into()], &hist).unwrap_err().contains("not one of this chat's images"));
        assert!(fetch_bases(&port, &owner, &["registry.example/private/x:1".into()], &hist).unwrap_err().contains("is private"));
        // The tool permits, then fetches, before the `--pull=never` build.
        let tool = include_str!("tools.rs");
        let tool = &tool[tool.find("async fn sandbox_image_build(").unwrap()..];
        assert!(tool.find("bases_ok(bases)?").unwrap() < tool.find("builds::fetch_bases(super::registry::shared(), &owner, bases").unwrap());
    }

    #[test]
    fn a_newer_base_and_another_platforms_are_fetched_before_the_build() {
        use super::super::registry::{Client, Manifest, PullError, Reference, Registry, Secret, Vault};
        use super::super::vm::run_image::{tests::{CLOSED, NO_RULES}, Rules};

        /// Says what it was asked; every image is there.
        struct Asked(Arc<Mutex<Vec<String>>>);
        impl Client for Asked {
            fn manifest(&self, r: &Reference, platform: &str, _: Option<&Secret>) -> Result<Manifest, PullError> {
                self.0.lock().unwrap().push(format!("newest {}", r.source()));
                Ok(Manifest { digest: "sha256:2".into(), platform: platform.into() })
            }
            fn pull(&self, _: &Reference, digest: &str, _: &str, _: Option<&Secret>, _: Duration) -> Result<String, PullError> {
                Ok(digest.into())
            }
            fn cached(&self, _: &Reference, _: Option<&str>) -> Option<String> {
                Some("sha256:2".into())
            }
            fn gather(&self, r: &Reference, platforms: &[String], _: Option<&Secret>, _: Duration) -> Result<Vec<Manifest>, PullError> {
                self.0.lock().unwrap().push(format!("{} for {}", r.source(), platforms.join("+")));
                Ok(Vec::new())
            }
        }
        struct Empty;
        impl Vault for Empty {
            fn put(&self, _: &str, _: &Secret) -> Result<(), String> {
                Ok(())
            }
            fn get(&self, _: &str) -> Result<Option<Secret>, String> {
                Ok(None)
            }
            fn remove(&self, _: &str) -> Result<(), String> {
                Ok(())
            }
        }

        let asked = Arc::new(Mutex::new(Vec::new()));
        let mut registry = Registry::new(Box::new(Asked(asked.clone())), Box::new(Empty), Box::new(|_: &OwnerKey| None), None);
        registry.platform = "linux/amd64".into();
        let owner = OwnerKey::new("b2e65e88-x", "b2e65e88-x");
        let hist = History { last_id: 1, records: vec![Record { target: "ducky-b2e65e88/base:1".into(), result: "succeeded".into(), ..Record::default() }] };
        let bases: Vec<String> = ["alpine:3.20", "base:1", "${BASE}"].map(String::from).into();
        let fetch = |rules: &Rules, options: &Options| {
            asked.lock().unwrap().clear();
            fetch_more_ruled(&registry, rules, &owner, &bases, &hist, options, "linux/amd64").map(|_| asked.lock().unwrap().clone())
        };
        assert_eq!(fetch(&NO_RULES, &Options::default()), Ok(Vec::new()), "neither asked: nothing is fetched twice");
        let pull = Options { pull: true, ..Options::default() };
        // This chat's own image and an argument have nothing newer to fetch.
        assert_eq!(fetch(&NO_RULES, &pull).unwrap(), ["newest docker.io/library/alpine:3.20"]);
        let arm = Options { platforms: vec!["linux/arm64".into()], ..Options::default() };
        assert_eq!(fetch(&NO_RULES, &arm).unwrap(), ["docker.io/library/alpine:3.20 for linux/amd64+linux/arm64"]);
        let own = Options { platforms: vec!["linux/amd64".into()], ..Options::default() };
        assert_eq!(fetch(&NO_RULES, &own), Ok(Vec::new()));
        // A closed project fetches nothing, though a base is here.
        assert!(fetch(&CLOSED, &pull).unwrap_err().contains("may not reach docker.io"));
        assert!(asked.lock().unwrap().is_empty());
        // Nor does one whose list doesn't have the base, for no platform.
        let off = Rules { listed: |_, image| Err(format!("{image} is not on the list.")), ..NO_RULES };
        for options in [&pull, &arm] {
            assert!(fetch(&off, options).unwrap_err().contains("alpine:3.20 is not on the list"));
            assert!(asked.lock().unwrap().is_empty(), "nothing was downloaded");
        }
        // A base named by its digest is built from the list made of its platforms.
        let pinned = "alpine@sha256:abcdef0123456789".to_string();
        let lists = fetch_more_ruled(&registry, &NO_RULES, &owner, std::slice::from_ref(&pinned), &hist, &arm, "linux/amd64").unwrap();
        assert_eq!(lists, BTreeMap::from([(pinned, "container-image://localhost/ducky-base/alpine:abcdef012345".to_string())]));
        let words = contexts::args(&Options { contexts: lists, ..Options::default() }).unwrap();
        assert_eq!(words, ["--build-context", "alpine@sha256:abcdef0123456789=container-image://localhost/ducky-base/alpine:abcdef012345"]);
    }

    #[test]
    fn a_built_image_is_named_after_its_chat() {
        let sbx = Sbx::new();
        let podman = Podman::with(STEPS, 0);
        let bases = RefCell::new(Vec::new());
        let note = |names: &[String]| {
            bases.borrow_mut().extend_from_slice(names);
            Ok(())
        };
        let got = image_build(Some(&podman), &sbx.owner(), &sbx.id, &app(), &to_box, &note).unwrap();
        assert_eq!(got["image"], "ducky-b2e65e88/app:dev");
        assert_eq!(got["build"], 1);
        assert!(podman.id("ducky-b2e65e88/app:dev").is_some());
        assert!(got["seconds"].as_f64().is_some());
        assert_eq!(*bases.borrow(), ["alpine:3.20"], "permitted bases are checked before the build");
        assert_eq!(podman.builds(), 1);
        assert_eq!(allow_card("work/app"), "Build a Docker image from work/app");
    }

    #[test]
    fn a_context_outside_the_sandbox_is_refused() {
        let sbx = Sbx::new();
        let other = Sbx::new();
        let podman = Podman::default();
        for context in [std::env::temp_dir().to_string_lossy().into_owned(), other.app.to_string_lossy().into_owned(), "../../elsewhere".into()] {
            let err = sbx.build(&podman, json!({"context": context, "tag": "app"})).unwrap_err();
            assert!(err.contains("outside this chat's sandbox"), "{context}: {err}");
        }
        let outside_file = std::env::temp_dir().join("Dockerfile").to_string_lossy().into_owned();
        let err = sbx.build(&podman, json!({"context": "work/app", "tag": "app", "dockerfile": outside_file})).unwrap_err();
        assert!(err.contains("dockerfile"), "{err}");
        assert_eq!(podman.builds(), 0);
    }

    #[test]
    fn a_context_holding_a_link_that_leaves_the_sandbox_is_refused() {
        let sbx = Sbx::new();
        let outside = std::env::temp_dir().join(format!("ducky-build-outside-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&outside).unwrap();
        let nested = sbx.app.join("src");
        std::fs::create_dir_all(&nested).unwrap();
        let out = nested.join("secrets");
        link(&out, &outside);
        // A link that stays inside the sandbox is fine.
        let lib = sbx.app.join("lib");
        std::fs::create_dir_all(sbx.app.parent().unwrap().join("shared")).unwrap();
        link(&lib, &sbx.app.parent().unwrap().join("shared"));

        let err = links_stay_inside(&sbx.app, &sbx.id).unwrap_err();
        assert!(err.contains("leads out of the sandbox") && err.contains("secrets"), "{err}");
        let podman = Podman::default();
        assert!(sbx.build(&podman, json!({"context": "work/app", "tag": "app"})).is_err());
        assert_eq!(podman.builds(), 0);

        unlink(&out);
        assert_eq!(links_stay_inside(&sbx.app, &sbx.id), Ok(()));
        unlink(&lib);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn a_bad_tag_is_refused() {
        let sbx = Sbx::new();
        let podman = Podman::default();
        for tag in ["", "App:dev", "--pull=always", "a/b"] {
            let err = sbx.build(&podman, json!({"context": "work/app", "tag": tag})).unwrap_err();
            assert!(err.contains("is not an image tag"), "{tag}: {err}");
        }
        assert_eq!(podman.builds(), 0);
    }

    #[test]
    fn an_unknown_field_is_refused() {
        let sbx = Sbx::new();
        let read = |more: Value| {
            let mut args = app();
            args.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            parse(&args, &paths::root().join(&sbx.id), &sbx.id).map(|req| req.options)
        };
        let err = read(json!({"secretz": ["npm"]})).unwrap_err();
        assert!(err.contains("'secretz'"), "{err}");
        // What the tool layer and the form send along is no option.
        assert_eq!(read(json!({"pretty": true, "conv_id": "x", "retry_of": "j", "cache": "normal", "platform": "", "target": ""})), Ok(Options::default()));
        // Every empty form of a field is that field left out.
        assert_eq!(read(json!({"secrets": [], "ssh": false, "cache_repo": "", "platforms": [], "output": null})), Ok(Options::default()));
    }

    #[test]
    fn the_option_fields_are_read_and_checked() {
        let sbx = Sbx::new();
        let read = |more: Value| {
            let mut args = app();
            args.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            parse(&args, &paths::root().join(&sbx.id), &sbx.id).map(|req| req.options)
        };
        let got = read(json!({"secrets": ["npm", "npm"], "ssh": true, "cache_repo": "ghcr.io/me/shop-cache", "platforms": ["linux/amd64"], "platform": "linux/arm64"})).unwrap();
        assert_eq!((got.secrets, got.ssh.as_deref(), got.cache_repo.as_deref()), (vec!["npm".to_string()], Some(DEFAULT_KEY), Some("ghcr.io/me/shop-cache")));
        assert_eq!(got.platforms, vm_build::platforms::ALLOWED);
        assert_eq!(read(json!({"ssh": "id_ed25519"})).unwrap().ssh.as_deref(), Some("id_ed25519"));
        // A value in place of a name is refused and never repeated, whatever its form.
        for secrets in [json!(["npm=hunter2"]), json!("hunter2"), json!([{"npm": "hunter2"}])] {
            let err = read(json!({ "secrets": secrets })).unwrap_err();
            assert!(err.contains("secrets") && !err.contains("hunter2"), "{err}");
        }
        for bad in [json!({"ssh": "/home/me/.ssh/id"}), json!({"cache_repo": "--tls-verify=false"}), json!({"platforms": ["windows/amd64"]}), json!({"target": "--privileged"})] {
            assert!(read(bad.clone()).is_err(), "{bad}");
        }
    }

    #[test]
    fn an_old_history_without_options_still_loads() {
        let mut old = serde_json::to_value(Record { id: 3, ..Record::default() }).unwrap();
        old.as_object_mut().unwrap().remove("options");
        assert_eq!(serde_json::from_value::<Record>(old).unwrap().id, 3);
    }

    #[test]
    fn a_refused_option_builds_and_records_nothing() {
        let sbx = Sbx::new();
        let podman = Podman::with(STEPS, 0);
        let mut args = app();
        args["cache_repo"] = json!("ghcr.io/me/shop-cache");
        args["cache_write"] = json!(true);
        let why = super::super::platform_notice::on_this_pc::sentence("build_cache").unwrap_or_else(|| vm_build::cache::AGENT_READS.to_string());
        assert_eq!(sbx.build(&podman, args).unwrap_err(), why);
        assert_eq!(podman.builds(), 0);
        assert!(history(&sbx.id).records.is_empty());
    }

    #[test]
    fn the_choices_reach_the_build_and_stay_in_its_record_by_name() {
        let sbx = Sbx::new();
        let podman = Podman::with(STEPS, 0);
        let mut args = app();
        args["cache_repo"] = json!("ghcr.io/me/shop-cache");
        args["platforms"] = json!(["linux/amd64"]);
        args["target"] = json!("dev");
        if let Some(later) = super::super::platform_notice::on_this_pc::sentence("build_cache") {
            assert_eq!((sbx.build(&podman, args).unwrap_err(), podman.builds()), (later, 0));
            return;
        }
        let got = sbx.build(&podman, args).unwrap();
        let argv = podman.0.lock().unwrap().calls.iter().find(|call| call[0] == "build").cloned().unwrap();
        for word in ["--target", "dev", "--cache-from", "ghcr.io/me/shop-cache", "--platform", "linux/amd64"] {
            assert!(argv.iter().any(|arg| arg == word), "{word}: {argv:?}");
        }
        let record = history(&sbx.id).records[0].clone();
        assert_eq!((record.options.cache_repo.as_deref(), record.options.platforms.len()), (Some("ghcr.io/me/shop-cache"), 1));
        assert!(got["warnings"].to_string().contains("No step came from the cache"), "{got}");
        // A retry sends the same request, and it is a good one.
        let again = request_again(&record);
        assert_eq!(
            again,
            json!({"context": "work/app", "dockerfile": "work/app/Dockerfile", "target": "dev", "platform": "", "tag": "app:dev", "cache": "normal",
                   "cache_repo": "ghcr.io/me/shop-cache", "platforms": ["linux/amd64"]})
        );
        assert_eq!(parse(&again, &paths::root().join(&sbx.id), &sbx.id).unwrap().options, record.options);
    }

    #[test]
    fn the_checked_dockerfile_is_out_of_every_sandbox_and_goes_again() {
        let sbx = Sbx::new();
        let file = CheckedFile::write("FROM alpine\n").unwrap();
        let path = file.0.clone();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "FROM alpine\n");
        assert!(path.starts_with(paths::root()) && !paths::is_sandbox_path(&path, &sbx.id));
        drop(file);
        assert!(!path.exists());
    }

    #[test]
    fn an_agents_ssh_means_the_one_saved_key() {
        let key = |saved: &[&str]| saved_key(Some(DEFAULT_KEY.into()), &saved.iter().map(|name| name.to_string()).collect::<Vec<_>>());
        assert_eq!(key(&["id_ed25519"]), Ok(Some("id_ed25519".into())));
        assert_eq!(key(&["a", "default"]), Ok(Some("default".into())));
        assert!(key(&[]).unwrap_err().contains("no saved SSH key"));
        assert!(key(&["a", "b"]).unwrap_err().contains("a, b"));
        assert_eq!(saved_key(None, &[]), Ok(None));
    }

    #[test]
    fn a_refused_base_image_or_a_missing_vm_builds_nothing() {
        let sbx = Sbx::new();
        let podman = Podman::default();
        let refuse = |names: &[String]| Err(format!("{} is not permitted", names.join(", ")));
        assert_eq!(image_build(Some(&podman), &sbx.owner(), &sbx.id, &app(), &to_box, &refuse).unwrap_err(), "alpine:3.20 is not permitted");
        assert_eq!(image_build(None, &sbx.owner(), &sbx.id, &app(), &to_box, &allow_all).unwrap_err(), NO_VM);
        assert!(parse(&json!({"context": "work/app", "tag": "app", "timeout_s": 0}), &paths::root().join(&sbx.id), &sbx.id).is_err());
        assert_eq!(podman.builds(), 0);
        assert!(history(&sbx.id).records.is_empty(), "nothing refused is recorded");
    }

    #[test]
    fn a_context_too_big_is_refused() {
        let sbx = Sbx::new();
        let many = sbx.app.join("many");
        std::fs::create_dir_all(&many).unwrap();
        for i in 0..10 {
            std::fs::write(many.join(i.to_string()), "").unwrap();
        }
        // app holds Dockerfile and many/ (2) plus 10 files: 12 entries.
        assert_eq!(walk(&sbx.app, &sbx.id, 11).unwrap_err(), TOO_BIG);
        assert_eq!(walk(&sbx.app, &sbx.id, 12), Ok(()));
    }

    // ------------------------------------------------------------ S7.21

    #[test]
    fn building_the_same_context_twice_reports_cache_and_no_changes() {
        let sbx = Sbx::new();
        let podman = Podman::with(STEPS, 0);
        let first = sbx.build(&podman, app()).unwrap();
        let second = sbx.build(&podman, app()).unwrap();
        assert_eq!(second["build"], 2);
        assert_eq!(second["cache"], json!({"cached": 1, "built": 1, "unknown": 0}));
        assert_eq!(second["changes"], json!([]));
        assert_eq!(second["previous_image"], "ducky-b2e65e88/app:dev-rollback");
        assert_eq!(first["previous_image"], Value::Null);
        let hist = history(&sbx.id);
        assert_eq!(hist.records.len(), 2);
        let record = &hist.records[1];
        assert_eq!((record.result.as_str(), record.builder.as_str(), record.platform.as_str()), ("succeeded", "5.4.2", "linux/amd64"));
        assert_eq!(record.job, job_id(&sbx.id, 2));
        assert_eq!(referenced_images(&hist), ["ducky-b2e65e88/app:dev-rollback"], "the rollback image is kept by cleanup");
    }

    #[test]
    fn a_changed_source_is_named_on_the_retry() {
        let sbx = Sbx::new();
        let podman = Podman::with(STEPS, 0);
        std::fs::write(sbx.app.join("main.rs"), "fn main() {}").unwrap();
        std::fs::write(sbx.app.join(".dockerignore"), "target\n*.log\n").unwrap();
        sbx.build(&podman, app()).unwrap();
        std::fs::write(sbx.app.join("main.rs"), "fn main() { println!(); }").unwrap();
        std::fs::create_dir_all(sbx.app.join("target")).unwrap();
        std::fs::write(sbx.app.join("target").join("out.bin"), "x").unwrap();
        std::fs::write(sbx.app.join("build.log"), "x").unwrap();
        let again = sbx.build(&podman, app()).unwrap();
        assert_eq!(again["changes"], json!(["changed main.rs"]), "ignored files don't count");
    }

    #[test]
    fn a_failed_later_stage_is_recorded_and_the_last_good_image_still_serves() {
        let sbx = Sbx::new();
        let podman = Podman::with(STEPS, 0);
        sbx.build(&podman, app()).unwrap();
        let good = podman.id("ducky-b2e65e88/app:dev");
        let failing = "[1/2] STEP 1/2: FROM node:22 AS frontend\n[1/2] STEP 2/2: RUN npm ci --token=s3cr3t\nnpm ERR! 404\n";
        podman.0.lock().unwrap().output = failing.into();
        podman.0.lock().unwrap().exit = 1;
        let err = sbx.build(&podman, app()).unwrap_err();
        assert!(err.starts_with("Build 2 failed at the frontend stage"), "{err}");
        assert_eq!(podman.id("ducky-b2e65e88/app:dev"), good, "build 1 still serves the app");
        let record = history(&sbx.id).records[1].clone();
        assert_eq!(record.failed_stage.as_deref(), Some("frontend"));
        assert_eq!(record.result, "failed");
    }

    #[test]
    fn a_cancelled_build_is_recorded_as_cancelled() {
        let sbx = Sbx::new();
        let podman = Podman::default();
        podman.0.lock().unwrap().cancelled = true;
        let err = sbx.build(&podman, app()).unwrap_err();
        assert!(err.starts_with("Build 1 cancelled"), "{err}");
        assert_eq!(history(&sbx.id).records[0].result, "cancelled");
        assert!(cancel(&podman, &sbx.id, 1).is_err(), "only a running build can be cancelled");
    }

    /// Podman, and a Cancel in the moment a build is recorded and its run not started: the
    /// budget is asked for there.
    struct Early<'a> {
        podman: &'a Podman,
        conv_id: &'a str,
        said: Mutex<Vec<Result<(), String>>>,
    }

    impl super::super::vm::Commands for Early<'_> {
        fn run(&self, op: &OperationKey, owner: &OwnerKey, job: &super::super::vm::JobSpec) -> super::super::vm::VmResult<super::super::vm::JobResult> {
            self.podman.run(op, owner, job)
        }
        fn cancel(&self, op: &OperationKey, _: super::super::vm::CancelReason) -> super::super::vm::VmResult<()> {
            Err(super::super::vm::VmError::NotFound { name: format!("operation {}", op.0) })
        }
    }
    impl super::super::vm::Health for Early<'_> {
        fn state(&self) -> super::super::vm::EngineState {
            super::super::vm::EngineState::Ready
        }
    }
    impl super::super::vm::Capacity for Early<'_> {
        fn budget(&self) -> super::super::vm::VmResult<super::super::vm::Budget> {
            let id = history(self.conv_id).last_id;
            held(&self.said).push(cancel(self, self.conv_id, id));
            Err(super::super::vm::VmError::Unavailable { op: "budget" })
        }
    }
    impl super::super::vm::Storage for Early<'_> {}
    impl super::super::vm::Services for Early<'_> {}
    impl super::super::vm::Recovery for Early<'_> {}
    impl super::super::vm::Installer for Early<'_> {}

    #[test]
    fn a_cancel_right_after_the_start_ends_the_build() {
        let sbx = Sbx::new();
        let podman = Podman::with(STEPS, 0);
        sbx.build(&podman, app()).unwrap();
        let good = podman.id("ducky-b2e65e88/app:dev");
        let early = Early { podman: &podman, conv_id: &sbx.id, said: Mutex::default() };
        let err = image_build(Some(&early), &sbx.owner(), &sbx.id, &app(), &to_box, &allow_all).unwrap_err();
        assert_eq!(*held(&early.said), [Ok(())], "the cancel is taken");
        assert!(err.starts_with("Build 2 cancelled"), "{err}");
        assert_eq!(history(&sbx.id).records[1].result, "cancelled");
        assert_eq!(podman.builds(), 1, "the cancelled build never ran");
        assert_eq!(podman.id("ducky-b2e65e88/app:dev"), good, "the last good image keeps its tag");
        assert!(cancel(&podman, &sbx.id, 2).unwrap_err().starts_with("No running build 2"), "it has ended");
        // The next build is its own.
        sbx.build(&podman, app()).unwrap();
        assert_eq!(podman.builds(), 2);
    }

    #[test]
    fn the_disk_watch_stops_a_build_that_has_not_started_its_run() {
        let owner = OwnerKey::new("b2e65e88-x", "b2e65e88-x");
        let podman = Podman::with(STEPS, 0);
        for (job, known_first) in [("disk-stop-before-the-job", false), ("disk-stop-before-the-run", true)] {
            let op = OperationKey(job.into());
            let _cancellable = vm_build::cancellable(op.clone());
            let watched = Watched::default();
            if known_first {
                watched.is(&podman, job);
                watched.stop(Some(&podman), "400 MB left.");
            } else {
                watched.stop(Some(&podman), "400 MB left.");
                watched.is(&podman, job);
            }
            let spec = Spec { tag: "app", dockerfile: None, context: "/sbx/work/app", timeout: DEFAULT_TIMEOUT, no_cache: false, build: 1, op, options: Options::default() };
            assert!(vm_build::build_with(&podman, &owner, &spec, None).cancelled, "{job}");
        }
        assert_eq!(podman.builds(), 0);
    }

    #[test]
    fn a_builder_without_stage_lines_marks_the_cache_unknown() {
        let sbx = Sbx::new();
        let podman = Podman::with("built it\n", 0);
        let got = sbx.build(&podman, app()).unwrap();
        assert_eq!(got["cache"], "unknown");
        assert!(!history(&sbx.id).records[0].stages_known);
    }

    #[test]
    fn oversized_output_is_bounded_and_history_is_pruned() {
        let sbx = Sbx::new();
        let podman = Podman::with(&format!("STEP 1/1: RUN yes\n{}", "y\n".repeat(20_000)), 0);
        let got = sbx.build(&podman, app()).unwrap();
        assert_eq!(got["output"].as_str().unwrap().chars().count(), vm_build::OUTPUT_CHARS);
        assert_eq!(history(&sbx.id).records[0].stages[0].log.chars().count(), vm_build::STAGE_LOG_CHARS);

        let record = |id: u64, started: f64, context: &str| Record {
            id,
            started,
            context: context.into(),
            inputs: Inputs { files: [("a".to_string(), "1".to_string())].into(), ..Default::default() },
            stages: vec![StageRecord { name: "s".into(), steps: 1, built: 1, log: "x".repeat(100), ..Default::default() }],
            ..Default::default()
        };
        let now = 100.0 * 86_400.0;
        let mut hist = History { last_id: 70, records: (1..=70).map(|id| record(id, now - 60.0 + id as f64, if id % 2 == 0 { "a" } else { "b" })).collect() };
        hist.records[0].started = now - 31.0 * 86_400.0;
        prune(&mut hist, now);
        assert_eq!(hist.records.len(), KEEP_BUILDS);
        assert_eq!(hist.records.iter().filter(|r| !r.stages[0].log.is_empty()).count(), KEEP_LOGS);
        assert!(hist.records.iter().all(|r| r.stages[0].built == 1), "cache counts outlive the logs");
        assert_eq!(hist.records.iter().filter(|r| !r.inputs.files.is_empty()).count(), 2, "inputs only on each context's newest build");
        hist.records.iter_mut().for_each(|r| r.error = Some("e".repeat(40_000)));
        prune(&mut hist, now);
        assert!(serde_json::to_vec(&hist).unwrap().len() <= KEEP_BYTES);
    }

    #[test]
    fn a_no_cache_rebuild_is_asked_for_and_recorded() {
        let sbx = Sbx::new();
        let podman = Podman::with(STEPS, 0);
        sbx.build(&podman, json!({"context": "work/app", "tag": "app", "no_cache": true})).unwrap();
        assert!(podman.0.lock().unwrap().calls.iter().any(|call| call[0] == "build" && call.contains(&"--no-cache".to_string())));
        assert!(history(&sbx.id).records[0].no_cache);
    }

    #[test]
    fn the_revision_is_read_from_a_checkout_in_the_sandbox() {
        let sbx = Sbx::new();
        let git = sbx.app.join(".git");
        std::fs::create_dir_all(git.join("refs").join("heads")).unwrap();
        std::fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let sha = "0123456789abcdef0123456789abcdef01234567";
        std::fs::write(git.join("refs").join("heads").join("main"), format!("{sha}\n")).unwrap();
        let sandbox = paths::root().join(&sbx.id);
        assert_eq!(revision(&sbx.app.join("src"), &sandbox), Some(sha.into()));
        std::fs::remove_dir_all(&git).unwrap();
        assert_eq!(revision(&sbx.app, &sandbox), None);
    }

    #[test]
    fn secrets_in_output_never_reach_history() {
        let sbx = Sbx::new();
        let podman = Podman::with("STEP 1/2: ARG NPM_TOKEN=s3cr3tvalue\nSTEP 2/2: RUN npm ci --build-arg PASS=hunter2\n", 0);
        sbx.build(&podman, app()).unwrap();
        let saved = std::fs::read_to_string(history_path(&sbx.id).unwrap()).unwrap();
        assert!(!saved.contains("s3cr3tvalue") && !saved.contains("hunter2"), "{saved}");
    }

    #[test]
    fn lines_show_while_the_build_runs() {
        let sbx = Sbx::new();
        let podman = Podman::with(STEPS, 0);
        let seen = Arc::new(Mutex::new(Vec::<(Lines, Record)>::new()));
        let (id, kept) = (sbx.id.clone(), Arc::clone(&seen));
        podman.0.lock().unwrap().during = Some(Box::new(move || {
            let cursor = kept.lock().unwrap().last().map_or(0, |(lines, _)| lines.next);
            let now = (lines_after(&id, 1, cursor), history(&id).records[0].clone());
            kept.lock().unwrap().push(now);
        }));
        sbx.build(&podman, app()).unwrap();
        let seen = seen.lock().unwrap();
        // Every line came once, in order, over the cursor.
        let texts: Vec<&str> = seen.iter().flat_map(|(lines, _)| lines.lines.iter().map(|line| line.text.as_str())).collect();
        assert_eq!(texts, STEPS.lines().collect::<Vec<_>>());
        let last = seen.iter().rev().find_map(|(lines, _)| lines.lines.last()).unwrap();
        assert_eq!((last.step, last.of), (2, 2));
        assert!(last.at > 0.0 && seen.iter().all(|(lines, _)| !lines.missed));
        // The Builds page reads the same from the history while it runs.
        let (_, running) = seen.last().unwrap();
        assert_eq!((running.result.as_str(), running.stages_known, running.stages[0].steps), ("running", true, 2));
        assert!(held(&LOGS).get(&job_id(&sbx.id, 1)).is_none(), "nothing stays in memory after it");
    }

    #[test]
    fn a_masked_value_never_reaches_the_file() {
        let sbx = Sbx::new();
        let podman = Podman::with("STEP 1/2: ARG NPM_TOKEN=s3cr3tvalue\nSTEP 2/2: RUN npm ci --build-arg PASS=hunter2\n", 0);
        podman.0.lock().unwrap().during = Some(Box::new(|| ()));
        sbx.build(&podman, app()).unwrap();
        let saved = std::fs::read_to_string(log_file(&log_dir(&sbx.id).unwrap(), 1)).unwrap();
        assert!(saved.contains("NPM_TOKEN") && !saved.contains("s3cr3tvalue") && !saved.contains("hunter2"), "{saved}");
    }

    #[test]
    fn a_restart_keeps_the_lines() {
        let sbx = Sbx::new();
        let dir = log_dir(&sbx.id).unwrap();
        update(&sbx.id, |hist| {
            begin(hist, Record { context: "c".into(), ..Record::default() });
            hist.records[0].job = job_id(&sbx.id, 1);
        })
        .unwrap();
        let log = Mutex::new(Log::default());
        held(&log).push("STEP 1/9: FROM alpine");
        save_log(&log, &log_file(&dir, 1)).unwrap();
        held(&log).push("STEP 4/9: RUN npm ci");
        save_log(&log, &log_file(&dir, 1)).unwrap();
        // The backend stopped here, halfway through a line.
        use std::io::Write;
        std::fs::OpenOptions::new().append(true).open(log_file(&dir, 1)).unwrap().write_all(b"{\"n\":2,\"te").unwrap();

        let got = lines_after(&sbx.id, 1, 1);
        assert_eq!((got.lines.len(), got.next, got.missed), (1, 2, false));
        assert_eq!((got.lines[0].text.as_str(), got.lines[0].step, got.lines[0].of), ("STEP 4/9: RUN npm ci", 4, 9));
        let record = history(&sbx.id).records[0].clone();
        assert_eq!((record.result.as_str(), record.stages[0].steps), ("interrupted", 2));
    }

    #[test]
    fn a_long_log_keeps_its_end_and_says_what_is_missing() {
        let sbx = Sbx::new();
        let file = log_file(&log_dir(&sbx.id).unwrap(), 1);
        let log = Mutex::new(Log::default());
        for _ in 0..5 {
            (0..LOG_LINES).for_each(|i| held(&log).push(&format!("line {i}")));
            save_log(&log, &file).unwrap();
        }
        assert!(std::fs::read_to_string(&file).unwrap().lines().count() <= 2 * LOG_LINES);
        let got = lines_after(&sbx.id, 1, 0);
        assert_eq!((got.lines.len(), got.next, got.missed), (LOG_LINES, 5 * LOG_LINES as u64, true));
        // Only the newest builds keep their lines.
        drop_old_logs(&log_dir(&sbx.id).unwrap(), KEEP_LOGS as u64);
        assert!(file.exists());
        drop_old_logs(&log_dir(&sbx.id).unwrap(), KEEP_LOGS as u64 + 1);
        assert!(!file.exists());
    }

    #[test]
    fn a_build_read_while_its_end_is_written_is_not_interrupted() {
        let sbx = Sbx::new();
        let job = job_id(&sbx.id, 1);
        update(&sbx.id, |hist| {
            begin(hist, Record { context: "c".into(), ..Record::default() });
            hist.records[0].job = job.clone();
            live().insert(job.clone());
        })
        .unwrap();
        let (asking, asked) = mpsc::channel();
        let reader = update(&sbx.id, |hist| {
            live().remove(&job);
            let id = sbx.id.clone();
            let reader = std::thread::spawn(move || {
                asking.send(()).unwrap();
                history(&id).records[0].result.clone()
            });
            asked.recv().unwrap();
            // Time for that read to come between the two.
            std::thread::sleep(Duration::from_millis(300));
            hist.records[0].result = "succeeded".into();
            reader
        })
        .unwrap();
        assert_eq!(reader.join().unwrap(), "succeeded");
    }

    #[test]
    fn a_build_its_backend_stopped_reads_interrupted_and_a_live_one_running() {
        let mut hist = History::default();
        for (i, job) in ["image-build-gone-1", "image-build-live-2"].into_iter().enumerate() {
            begin(&mut hist, Record { context: format!("c{i}"), ..Record::default() });
            hist.records[i].job = job.into();
        }
        live().insert("image-build-live-2".into());
        settle(&mut hist);
        live().remove("image-build-live-2");
        assert_eq!(hist.records[0].result, "interrupted", "the backend that ran it stopped: one outcome, not running");
        assert!(hist.records[0].error.as_deref().is_some_and(|e| e.contains("Build again")));
        assert_eq!(hist.records[1].result, "running", "a build this backend runs stays running");
    }
}
