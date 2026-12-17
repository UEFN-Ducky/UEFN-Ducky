//! `sandbox_image_build(context, tag, dockerfile="", timeout_s=1800, no_cache=false)` (S7.2):
//! the request is checked against the calling chat's sandbox here, then `vm::build` runs
//! `podman build` in Ducky's Linux VM. `podman build` reads the context on the PC, outside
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

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, UNIX_EPOCH};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::paths;
use super::vm::build::{self as vm_build, Run, Spec, DEFAULT_TIMEOUT};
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
    let no_cache = args.get("no_cache").and_then(Value::as_bool).unwrap_or(false);
    Ok(Request { context, tag, dockerfile, timeout: Duration::from_secs_f64(seconds), no_cache })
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

/// The chat's build history (empty when it has none or the file is unreadable).
pub fn history(conv_id: &str) -> History {
    let mut hist = load(conv_id);
    settle(&mut hist);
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
    let mut hist = history(conv_id);
    let out = change(&mut hist);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec(&hist).map_err(|error| error.to_string())?).map_err(|error| error.to_string())?;
    std::fs::rename(&tmp, &path).map_err(|error| error.to_string())?;
    Ok(out)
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
    record.stages = run
        .stages
        .iter()
        .map(|stage| {
            let (cached, built, unknown) = stage.cache();
            StageRecord { name: stage.name.clone(), steps: stage.steps.len(), cached, built, unknown, log: stage.log.clone() }
        })
        .collect();
    record.image_id = run.image_id.clone();
    record.rollback = run.rollback.clone();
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

/// Stops the chat's running build `id`.
pub fn cancel(engine: &dyn Engine, conv_id: &str, id: u64) -> Result<(), String> {
    let hist = history(conv_id);
    let record = hist.records.iter().find(|r| r.id == id && r.result == "running").ok_or_else(|| format!("No running build {id} in this chat."))?;
    vm_build::cancel(engine, &OperationKey(record.job.clone()))
}

/// How long the pull of one missing base may take.
pub const BASE_PULL_TIMEOUT: Duration = Duration::from_secs(900);

/// Every `FROM` base the VM doesn't have yet is pulled before the build, through the same
/// registry port (`resolver`, S7.18) and grants as a run's pull: `podman build --pull=never`
/// never fetches, so a fresh store failed every build with "image not known". Each base is
/// named as a run names it (`containers::run_name`): this chat's own build stays local,
/// another chat's is refused. A base built from an argument (`$BASE`) is the builder's.
pub fn fetch_bases(resolver: &dyn super::vm::run_image::Resolver, owner: &OwnerKey, bases: &[String], hist: &History) -> Result<(), String> {
    use super::vm::run_image::unresolved_message;
    for base in bases.iter().filter(|base| !base.contains('$')) {
        let full = super::containers::run_name(owner, base, hist)?;
        let failed = |why| format!("The base image can't be used: {}", unresolved_message(base, &why));
        let resolved = resolver.resolve(owner, &full).map_err(failed)?;
        if !resolved.cached {
            resolver.pull(owner, &full, &resolved, BASE_PULL_TIMEOUT).map_err(failed)?;
        }
    }
    Ok(())
}

fn job_id(conv_id: &str, id: u64) -> String {
    format!("image-build-{conv_id}-{id}")
}

// ---------------------------------------------------------------- the tool

/// The whole tool: checks, permitted bases (S7.18), preflight, the recorded build. Answers
/// `{build, image, output, seconds, stages, cache, previous_image, warnings, changes}`;
/// a failed build is an error naming its build number and stage, still recorded.
pub fn image_build(
    engine: Option<&dyn Engine>,
    owner: &OwnerKey,
    conv_id: &str,
    args: &Value,
    to_box: &dyn Fn(&Path) -> Option<String>,
    bases_ok: &dyn Fn(&[String]) -> Result<(), String>,
) -> Result<Value, String> {
    let sandbox = paths::sandbox_dir(conv_id, false)?;
    let req = parse(args, &sandbox, conv_id)?;
    links_stay_inside(&req.context, conv_id)?;
    let dockerfile_text = dockerfile_text(&req);
    bases_ok(&vm_build::base_images(&dockerfile_text))?;
    let engine = engine.ok_or(NO_VM)?;
    let in_vm = |path: &Path| to_box(path).ok_or_else(|| format!("Ducky's Linux VM can't see '{}'.", path.display()));
    let context = in_vm(&req.context)?;
    let dockerfile = req.dockerfile.as_deref().map(in_vm).transpose()?;
    let (builder, platform) = vm_build::builder(engine, owner);

    let record = Record {
        chat: owner.chat.clone(),
        context: req.context.to_string_lossy().into_owned(),
        inputs: inputs(&req.context),
        target: vm_build::image_name(owner, &req.tag),
        warnings: vm_build::preflight(&dockerfile_text, &platform),
        platform,
        builder,
        revision: revision(&req.context, &sandbox),
        no_cache: req.no_cache,
        started: paths::now(),
        ..Default::default()
    };
    let id = update(conv_id, |hist| {
        let id = begin(hist, record);
        let job = job_id(conv_id, id);
        live().insert(job.clone());
        hist.records.last_mut().expect("begun").job = job;
        id
    })?;
    let spec = Spec { tag: &req.tag, dockerfile: dockerfile.as_deref(), context: &context, timeout: req.timeout, no_cache: req.no_cache, build: id, op: OperationKey(job_id(conv_id, id)) };
    let run = vm_build::build(engine, owner, &spec);
    let record = update(conv_id, |hist| {
        live().remove(&job_id(conv_id, id));
        finish(hist, id, &run);
        let record = hist.records.iter().find(|r| r.id == id).cloned().unwrap_or_default();
        prune(hist, paths::now());
        record
    })?;

    if let Some(error) = &run.error {
        let at = record.failed_stage.as_deref().map(|stage| format!(" at the {stage} stage")).unwrap_or_default();
        let kept = if run.cancelled { "" } else { " The previous image, if any, keeps its tag." };
        return Err(format!("Build {id} {}{at}: {error}{kept}\n{}", record.result, run.output));
    }
    let total = record.stages.iter().fold((0, 0, 0), |(c, b, u), s| (c + s.cached, b + s.built, u + s.unknown));
    Ok(json!({
        "build": id,
        "image": record.target,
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
